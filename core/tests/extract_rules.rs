//! Extraction rules from the Python test suite (spec §16.8, the parts that do not need a fetch:
//! SCR-01, 08, 12, 14, 20, 21, 22, 23) and the caps of design 5.4, each hit exactly.

use la_commu_core::extract::{extract, Extracted, Limits, PageInput, Stop, MAX_PROMPT_CHARS};

fn page(body: &str, base: &str, limits: &Limits) -> Extracted {
    let input = PageInput {
        body: body.as_bytes(),
        media_type: "text/html",
        charset: Some("utf-8"),
        final_url: base,
        source_url: base,
    };
    extract(&input, limits)
}

fn html(body: &str, base: &str) -> Extracted {
    page(body, base, &Limits::DEFAULT)
}

#[test]
fn scr_01_strips_scripts_chrome_and_hidden_blocks() {
    let body = r#"
        <html>
            <head><script>console.log('hidden')</script><style>p {}</style></head>
            <body>
                <header>Site banner</header>
                <nav>Home | About</nav>
                <noscript>Enable JS</noscript>
                <main><article><header><h1>Producer</h1></header><p>Remote role</p></article></main>
                <footer>Copyright</footer>
            </body>
        </html>
    "#;
    let out = html(body, "https://jobs.example.com");
    assert_eq!(out.text, "Producer\nRemote role");
}

#[test]
fn scr_08_text_plain_and_xhtml() {
    let input = PageInput {
        body: b"  Gameplay Programmer \n\n Lyon ",
        media_type: "text/plain",
        charset: None,
        final_url: "https://jobs.example.com/plain",
        source_url: "https://jobs.example.com/plain",
    };
    let plain = extract(&input, &Limits::DEFAULT);
    assert_eq!(plain.text, "Gameplay Programmer\nLyon");
    assert!(plain.links.is_empty());
    let input = PageInput {
        body: b"<html><body><p>Tech Artist</p></body></html>",
        media_type: "application/xhtml+xml",
        charset: Some("utf-8"),
        final_url: "https://jobs.example.com/xhtml",
        source_url: "https://jobs.example.com/xhtml",
    };
    assert_eq!(extract(&input, &Limits::DEFAULT).text, "Tech Artist");
}

#[test]
fn scr_12_and_14_charsets() {
    let input = PageInput {
        body: b"<p>Concepteur de niveaux, Montr\xe9al</p>",
        media_type: "text/html",
        charset: Some("iso-8859-1"),
        final_url: "https://x.com/",
        source_url: "https://x.com/",
    };
    assert_eq!(
        extract(&input, &Limits::DEFAULT).text,
        "Concepteur de niveaux, Montréal"
    );
    let body = "<p>Développeur gameplay</p>";
    for label in ["idna", "x-no-such-codec"] {
        let input = PageInput {
            body: body.as_bytes(),
            media_type: "text/html",
            charset: Some(label),
            final_url: "https://x.com/",
            source_url: "https://x.com/",
        };
        assert_eq!(
            extract(&input, &Limits::DEFAULT).text,
            "Développeur gameplay"
        );
    }
}

#[test]
fn scr_20_links_resolve_against_the_final_url() {
    let body = r#"
        <nav><a href="/about">About</a></nav>
        <main>
            <a href="https://jobs.lever.co/studio/123#apply">Senior Artist</a>
            <a href="456">Animator</a>
            <a href="https://jobs.lever.co/studio/123">Senior Artist (again)</a>
            <a href="//boards.greenhouse.io/studio/jobs/789">Producer</a>
            <a href="mailto:jobs@studio.example.com">Email us</a>
            <a href="javascript:void(0)">Menu</a>
            <a>No href</a>
        </main>
    "#;
    let out = html(body, "https://studio.example.com/en/careers/");
    assert_eq!(
        out.links,
        [
            "https://jobs.lever.co/studio/123",
            "https://studio.example.com/en/careers/456",
            "https://boards.greenhouse.io/studio/jobs/789"
        ]
    );
}

#[test]
fn scr_21_labels_from_the_first_named_anchor() {
    let long_title = "Game Designer ".repeat(20);
    let body = format!(
        r#"
        <main>
            <a href="https://www.linkedin.com/company/studio"><span></span></a>
            <a href="https://www.linkedin.com/company/studio">Follow us</a>
            <a href="/jobs/1"><span>Senior   Game</span>
               <span>Designer</span></a>
            <a href="/jobs/1">Apply</a>
            <a href="/jobs/2" title="Level Designer"></a>
            <a href="/jobs/3" aria-label="Narrative Designer"> </a>
            <a href="/jobs/4">{long_title}</a>
            <a href="/jobs/5"></a>
        </main>
    "#
    );
    let out = html(&body, "https://studio.example.com/careers");
    let collapsed: String = long_title.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = collapsed.chars().take(80).collect();
    assert_eq!(
        out.label("https://www.linkedin.com/company/studio"),
        Some("Follow us")
    );
    assert_eq!(
        out.label("https://studio.example.com/jobs/1"),
        Some("Senior Game Designer")
    );
    assert_eq!(
        out.label("https://studio.example.com/jobs/2"),
        Some("Level Designer")
    );
    assert_eq!(
        out.label("https://studio.example.com/jobs/3"),
        Some("Narrative Designer")
    );
    assert_eq!(
        out.label("https://studio.example.com/jobs/4"),
        Some(cut.as_str())
    );
    assert!(out
        .links
        .iter()
        .any(|l| l == "https://studio.example.com/jobs/5"));
    assert_eq!(out.label("https://studio.example.com/jobs/5"), None);
}

const LINKEDIN_POST_HTML: &str = r#"
    <main>
        <section class="core-rail">
            <article class="main-feed-activity" data-activity-urn="urn:li:activity:1">
                Laser Rabbit is hiring a Level Designer
                <a href="https://lnkd.in/level-designer">Apply</a>
            </article>
            <section class="comment">Good luck with the hiring!</section>
            <section class="core-section-container my-3 related-posts" data-nosnippet="true">
                More Relevant Posts
                <article class="main-feed-activity" data-activity-urn="urn:li:activity:2">
                    Squanch Games is hiring a Senior Designer
                    <a href="https://ats.rippling.com/squanch/senior-designer">Senior Designer</a>
                </article>
            </section>
        </section>
    </main>
"#;

#[test]
fn scr_22_linkedin_related_posts_are_dropped() {
    for host in ["www.linkedin.com", "fr.linkedin.com"] {
        let out = html(
            LINKEDIN_POST_HTML,
            &format!("https://{host}/feed/update/urn:li:activity:1"),
        );
        assert!(out.text.contains("Laser Rabbit is hiring a Level Designer"));
        assert!(out.text.contains("Good luck with the hiring!"));
        assert!(!out.text.contains("Squanch"));
        assert!(!out.text.contains("More Relevant Posts"));
        assert_eq!(out.links, ["https://lnkd.in/level-designer"]);
    }
}

#[test]
fn scr_23_related_posts_kept_on_other_sites() {
    let out = html(LINKEDIN_POST_HTML, "https://notlinkedin.com/post");
    assert!(out
        .text
        .contains("Squanch Games is hiring a Senior Designer"));
}

// ---- caps (design 5.4) -------------------------------------------------------------------

fn limits(f: impl FnOnce(&mut Limits)) -> Limits {
    let mut l = Limits::DEFAULT;
    f(&mut l);
    l
}

#[test]
fn kept_and_scanned_tags_are_counted_separately() {
    let out = html(
        "<p>a</p><nav><i>x</i><i>y</i></nav><p>b</p>",
        "https://x.com/",
    );
    assert_eq!(out.kept_tags, 4);
    assert_eq!(out.scanned_tags, 10);
    assert_eq!(out.stop, None);
    assert!(!out.needs_cap_note());
    assert!(out.cap_warnings("https://x.com/").is_empty());
}

#[test]
fn kept_tag_cap_stops_exactly() {
    let body = "<p>one</p><p>two</p><p>three</p><p>four</p>";
    let out = page(body, "https://x.com/", &limits(|l| l.max_kept_tags = 4));
    assert_eq!(out.stop, Some(Stop::KeptTags));
    assert_eq!(out.kept_tags, 4);
    assert_eq!(out.stop_offset, "<p>one</p><p>two</p>".len());
    assert_eq!(out.text, "one\ntwo");
    assert!(out.needs_cap_note());
    assert_eq!(
        out.cap_warnings("https://x.com/job"),
        [format!(
            "✂️ Stopped parsing https://x.com/job after 4 tags at byte 20 of {}",
            body.len()
        )]
    );
}

#[test]
fn scanned_tag_cap_counts_dropped_subtrees() {
    let body = "<p>a</p><nav><i>1</i><i>2</i><i>3</i></nav><p>b</p>";
    let out = page(body, "https://x.com/", &limits(|l| l.max_scanned_tags = 6));
    assert_eq!(out.stop, Some(Stop::ScannedTags));
    assert_eq!(out.scanned_tags, 6);
    assert_eq!(out.kept_tags, 2);
    assert_eq!(out.text, "a");
    assert_eq!(out.stop_offset, "<p>a</p><nav><i>1</i><i>".len());
}

#[test]
fn depth_cap_stops_the_scan() {
    let body = "<div><div><div><div>deep</div></div></div></div><p>after</p>";
    let out = page(body, "https://x.com/", &limits(|l| l.max_depth = 3));
    assert_eq!(out.stop, Some(Stop::Depth));
    assert_eq!(out.text, "");
    assert!(out.needs_cap_note());
}

#[test]
fn link_caps_keep_page_order_then_job_links() {
    let body = concat!(
        "<a href='/a'>a</a><a href='/b'>b</a><a href='/c'>c</a>",
        "<a href='/d'>d</a><a href='/jobs/1'>j1</a><a href='https://other.com/x'>o</a>",
        "<a href='/careers/2'>c2</a><a href='/e'>e</a>"
    );
    let base = "https://studio.example.com/";
    let out = page(body, base, &limits(|l| l.max_links = 3));
    assert_eq!(
        out.links,
        [
            "https://studio.example.com/a",
            "https://studio.example.com/b",
            "https://studio.example.com/c",
            "https://studio.example.com/jobs/1",
            "https://other.com/x",
            "https://studio.example.com/careers/2"
        ]
    );
    assert!(out.links_capped);
    assert!(!out.preferred_skipped);
    assert!(!out.needs_cap_note());
    assert_eq!(
        out.cap_warnings(base),
        [format!("🔗 Kept 6 links from {base}")]
    );
    let out = page(body, base, &limits(|l| l.max_links = 2));
    assert_eq!(out.links.len(), 4);
    assert!(out.preferred_skipped);
    assert!(out.needs_cap_note());
}

#[test]
fn href_cap_stops_resolution() {
    let body = "<a href='/a'>a</a><a href='/b'>b</a><a href='/a'>again</a><a href='/c'>c</a>";
    let out = page(body, "https://x.com/", &limits(|l| l.max_hrefs = 2));
    assert_eq!(out.links, ["https://x.com/a", "https://x.com/b"]);
    assert!(out.hrefs_capped);
    assert!(out.needs_cap_note());
}

#[test]
fn link_length_and_byte_caps() {
    let long = format!("/{}", "x".repeat(3000));
    let body = format!("<a href='{long}'>long</a><a href='/short'>s</a><a href='/other'>o</a>");
    let out = html(&body, "https://x.com/");
    assert_eq!(out.links, ["https://x.com/short", "https://x.com/other"]);
    let out = page(&body, "https://x.com/", &limits(|l| l.max_link_bytes = 25));
    assert_eq!(out.links, ["https://x.com/short"]);
    assert!(out.links_capped);
}

#[test]
fn text_cap_equals_the_prompt_slice() {
    let mut body = String::new();
    let mut python_text = Vec::new();
    for i in 0..4000 {
        let line = format!("Line {i} of the job description with some words");
        body.push_str(&format!("<p>{line}</p>\n"));
        python_text.push(line);
    }
    let full = python_text.join("\n");
    let want: String = full.chars().take(MAX_PROMPT_CHARS).collect();
    let out = html(&body, "https://x.com/");
    assert_eq!(out.text, want);
    assert_eq!(out.text_chars, MAX_PROMPT_CHARS);
    assert!(out.text_truncated);
    assert_eq!(out.stop, None);
    assert!(!out.needs_cap_note());
}

#[test]
fn degraded_caps_apply() {
    let body: String = (0..40).map(|i| format!("<p>{i}</p>")).collect();
    let base = Limits {
        max_kept_tags: 40,
        ..Limits::DEFAULT
    };
    let out = page(&body, "https://x.com/", &base.degraded(1));
    assert_eq!(out.kept_tags, 20);
    assert_eq!(out.stop, Some(Stop::KeptTags));
    let out = page(&body, "https://x.com/", &base.degraded(2));
    assert_eq!(out.kept_tags, 10);
}

#[test]
fn https_links_and_cap_note_text() {
    let out = html(
        "<a href='http://a.com/x'>a</a><a href='https://b.com/y'>b</a>",
        "https://x.com/",
    );
    assert_eq!(out.https_links(), ["https://b.com/y"]);
    assert_eq!(
        la_commu_core::extract::cap_note("https://x.com/job"),
        "Only part of https://x.com/job could be read; jobs further down the page may be missing."
    );
}
