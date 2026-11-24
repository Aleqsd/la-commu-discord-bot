//! Generated pages, deterministic and without I/O: the isolate warm-up page (design 5.5) and the
//! benchmark and edge-probe pages (design 5.7: `adversarial`, `dense`, `spa`).

use std::fmt::Write as _;

use super::{extract, Limits, PageInput};

/// Size of the warm-up page.
pub const WARMUP_BYTES: usize = 64 * 1024;
/// Size of the benchmark pages.
pub const BENCH_BYTES: usize = 3_000_000;
/// Base URL used with the warm-up page: a LinkedIn host, so the class check runs on every tag.
pub const WARMUP_BASE: &str = "https://www.linkedin.com/posts/studio_warm-up";
/// Source URL used with the synthetic pages.
pub const SYNTHETIC_SOURCE: &str = "https://studio.example.com/careers";

/// A page that exercises every construct the extractor handles: nested markup, every dropped
/// subtree, page chrome and kept chrome, entities, relative and absolute links, labels from text,
/// `title` and `aria-label`, comments, CDATA, string containers, marked sections, void-element
/// quirks and a LinkedIn `related-posts` block. About `target` bytes.
pub fn warmup_page(target: usize) -> String {
    let mut s = String::with_capacity(target + 4096);
    s.push_str(concat!(
        "<!DOCTYPE html>\n<html lang=\"fr\"><head><meta charset=\"utf-8\">",
        "<title>Warm-up &amp; jobs &ndash; Studio</title>",
        "<style>.job{color:red}/* </div> */</style>",
        "<script>var s = \"</div><p>not text</p>\"; if (1 < 2 && s) {}</script>",
        "<link rel=\"stylesheet\" href=\"/x.css\"><?xml-stylesheet href=\"x\"?>",
        "</head>\n<body class=\"page\">\n",
        "<header class=\"site\"><nav><a href=\"/home\">Home</a></nav>",
        "<img src=\"logo.png\" alt=\"logo\"> Top banner</header>\n",
        "<main><article><header><h1>Senior Game Artist</h1></header>\n",
    ));
    let mut i = 0usize;
    while s.len() < target {
        fill_template(&mut s, WARMUP_SECTION, i, i % 7);
        i += 1;
    }
    s.push_str("</article></main>\n<footer>page footer <a href=\"/legal\">Legal</a></footer>\n</body></html>\n");
    s
}

/// One block of the warm-up page; `{i}` is the block number and `{m}` the number modulo 7.
const WARMUP_SECTION: &str = concat!(
    "<section class=\"job c{m}\" data-id=\"{i}\" style=\"--x:{i}\">",
    "<h2>Job {i} &mdash; caf&eacute; &#233;&#x41;&nbsp;&unknownentity; &amp co</h2>\n",
    "<p>Line one<br>line two<br/>text <b>bold</b> &lt;tag&gt; </p>\n",
    "<a href=\"/jobs/{i}?ref=list&amp;pos={i}#apply\" title=\"Job {i}\"><span class=\"t\">Apply {i}</span></a>\n",
    "<a href='https://jobs.lever.co/studio/{i}' aria-label=\"Lever {i}\"></a> ",
    "<a href=\"mailto:jobs@studio.example.com\">mail</a> <a href=\"../team/{i}\">Team</a>\n",
    "<!-- comment {i} -- ><![CDATA[cdata {i}]]><template><p>tpl {i}</p></template>",
    "<ruby>art<rt>a</rt><rp>(</rp></ruby>\n",
    "<textarea>ta {i}</textarea><select><option>opt {i}</option></select>\n",
    "<svg viewBox=\"0 0 1 1\"><text>svg</text><style>x{}</style></svg><noscript>ns</noscript>\n",
    "<div class=\"card related-posts\">related {i} <a href=\"https://lnkd.in/r{i}\">r</a></div>\n",
    "<![if !IE]><p>conditional {i}</p><![endif]>",
    "<footer>section footer {i}</footer></section>\n",
);

/// Appends `template` with `{i}` and `{m}` replaced by `i` and `m`. The warm-up runs first in a
/// new isolate, where `core::fmt` would have to be compiled before it could be used.
fn fill_template(out: &mut String, template: &str, i: usize, m: usize) {
    let mut rest = template;
    while let Some(p) = rest.find('{') {
        let (head, tail) = rest.split_at(p);
        out.push_str(head);
        if let Some(after) = tail.strip_prefix("{i}") {
            push_decimal(out, i);
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{m}") {
            push_decimal(out, m);
            rest = after;
        } else {
            out.push('{');
            rest = tail.get(1..).unwrap_or("");
        }
    }
    out.push_str(rest);
}

/// Appends the decimal digits of `n`.
fn push_decimal(out: &mut String, mut n: usize) {
    let mut digits = [0u8; 20];
    let mut len = 0;
    for d in digits.iter_mut() {
        // `n % 10` is below 10.
        *d = b'0' + (n % 10) as u8;
        len += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    for d in digits.iter().take(len).rev() {
        out.push(char::from(*d));
    }
}

/// Dense markup, one-character text nodes and one unique root-relative link per card
/// (`_design/scanbench/gen_adversarial.py`).
pub fn adversarial(target: usize) -> String {
    let mut s = String::with_capacity(target + 256);
    s.push_str("<!doctype html><html><head><title>t</title></head><body><main>");
    let mut i = 0usize;
    while s.len() < target {
        let _ = writeln!(
            s,
            "<div class=\"card c{m}\" data-id=\"{i}\" style=\"--x:{i}\"><a href=\"/jobs/{i}?ref=list&amp;pos={i}\" title=\"Job {i}\"><span class=\"t\">x</span></a><i aria-hidden=\"true\"></i></div>",
            m = i % 7,
        );
        i += 1;
    }
    s.push_str("</main></body></html>");
    s
}

/// Nested tags with tiny text and no links: hits the tag caps.
pub fn dense(target: usize) -> String {
    let mut s = String::with_capacity(target + 256);
    s.push_str("<!doctype html><html><head><title>dense</title></head><body>");
    let mut i = 0usize;
    while s.len() < target {
        let _ = writeln!(
            s,
            "<div class=\"d{m}\"><span><b>{i}</b><i>x</i></span><em>y</em></div>",
            m = i % 5
        );
        i += 1;
    }
    s.push_str("</body></html>");
    s
}

/// A single-page-app shell: a large inline JSON state before the body, then article markup.
pub fn spa(target: usize) -> String {
    let mut s = String::with_capacity(target + 4096);
    s.push_str("<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Careers - Studio</title></head>\n");
    s.push_str("<script id=\"__NEXT_DATA__\" type=\"application/json\">{\"props\": {\"pageProps\": {\"jobs\": [");
    let json_target = target / 3;
    let mut i = 0usize;
    while s.len() < json_target {
        if i > 0 {
            s.push_str(", ");
        }
        let _ = write!(
            s,
            "{{\"id\": {i}, \"title\": \"D\u{e9}veloppeur\u{b7}se Rust senior {i}\", \"company\": \"ACME {i}\", \"desc\": \"{d}\", \"tags\": [\"rust\", \"wasm\", \"cloud\"]}}",
            d = "Lorem ipsum dolor sit amet, <b>consectetur</b> adipiscing elit ".repeat(3),
        );
        i += 1;
    }
    s.push_str("]}}}</script><body class=\"app\"><div id=\"__next\"><main>\n");
    let mut j = 0usize;
    while s.len() < target {
        let _ = write!(
            s,
            concat!(
                "<section class=\"post\"><h2>Opening {j}: Technical Artist</h2>",
                "<p>We are looking for a technical artist to join the team in Lyon. Unity, Houdini, shaders. ",
                "Remote friendly &amp; flexible hours.</p>",
                "<a href=\"/careers/technical-artist-{j}\">Technical Artist {j}</a> ",
                "<a href=\"https://www.example.org/ref/{j}\">Reference {j}</a></section>\n",
            ),
            j = j,
        );
        j += 1;
    }
    s.push_str("</main></div></body></html>");
    s
}

/// A synthetic page by name (`adversarial`, `dense`, `spa`, `warmup`), about `target` bytes.
pub fn page(kind: &str, target: usize) -> Option<String> {
    match kind {
        "adversarial" => Some(adversarial(target)),
        "dense" => Some(dense(target)),
        "spa" => Some(spa(target)),
        "warmup" => Some(warmup_page(target)),
        _ => None,
    }
}

/// Step 1-2 of the isolate warm-up (design 5.5): extract the warm-up page with a LinkedIn base
/// and build its links section. Returns a value derived from the output so the work is kept.
pub fn warm_up_extractor() -> usize {
    let page = warmup_page(WARMUP_BYTES);
    let input = PageInput {
        body: page.as_bytes(),
        media_type: "text/html",
        charset: Some("utf-8"),
        final_url: WARMUP_BASE,
        source_url: WARMUP_BASE,
    };
    let out = extract(&input, &Limits::DEFAULT);
    let section = out.links_section(WARMUP_BASE);
    out.text.len() + out.links.len() + section.len() + out.kept_tags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_have_the_requested_size() {
        assert!(warmup_page(WARMUP_BYTES).len() >= WARMUP_BYTES);
        assert!(adversarial(100_000).len() >= 100_000);
        assert!(dense(50_000).len() >= 50_000);
        assert!(spa(200_000).len() >= 200_000);
        assert!(page("nope", 10).is_none());
    }

    #[test]
    fn template_fill_matches_format() {
        let mut s = String::new();
        fill_template(&mut s, "a{i}b{m}{c}{{}}{", 1234, 5);
        assert_eq!(s, "a1234b5{c}{{}}{");
        for n in [0usize, 7, 10, 99, 100, 65_535, usize::MAX] {
            let mut d = String::new();
            push_decimal(&mut d, n);
            assert_eq!(d, n.to_string());
        }
    }

    #[test]
    fn warm_up_reaches_every_rule() {
        let page = warmup_page(WARMUP_BYTES);
        let input = PageInput {
            body: page.as_bytes(),
            media_type: "text/html",
            charset: None,
            final_url: WARMUP_BASE,
            source_url: WARMUP_BASE,
        };
        let out = extract(&input, &Limits::DEFAULT);
        assert!(out
            .text
            .starts_with("Warm-up & jobs \u{2013} Studio\nSenior Game Artist"));
        assert!(!out.text.contains("related 0"));
        assert!(!out.text.contains("not text"));
        assert!(!out.text.contains("tpl 0"));
        assert!(out.text.contains("cdata 0"));
        assert!(out.text.contains("section footer 0"));
        assert!(!out.text.contains("page footer"));
        assert!(out
            .links
            .iter()
            .any(|l| l == "https://www.linkedin.com/jobs/0?ref=list&pos=0"));
        assert!(!out.links.iter().any(|l| l.starts_with("https://lnkd.in/")));
        assert_eq!(out.label("https://jobs.lever.co/studio/0"), Some("Lever 0"));
        assert!(warm_up_extractor() > 0);
    }
}
