//! `urllib.parse` parity, and the `BaseJoin` differential (design 5.7.2): every fast path must equal
//! the full port, on all hrefs of the benchmark pages and a synthetic list, for 5 bases.

mod common;

use common::{fixture, strings};
use la_commu_core::pyurl::{self, BaseJoin};
use serde_json::Value;

fn opt(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

#[test]
fn urlsplit_hostname_port_match_python() {
    let golden = fixture("pyurl-golden.json");
    for row in golden["split"].as_array().unwrap() {
        let url = row["url"].as_str().unwrap();
        let got = pyurl::urlsplit(url, "");
        if row.get("error").is_some() {
            assert!(got.is_err(), "urlsplit({url:?}) should fail");
            continue;
        }
        let s = got.unwrap_or_else(|e| panic!("urlsplit({url:?}): {e}"));
        assert_eq!(s.scheme, row["scheme"].as_str().unwrap(), "{url:?}");
        assert_eq!(s.netloc, row["netloc"].as_str().unwrap(), "{url:?}");
        assert_eq!(s.path, row["path"].as_str().unwrap(), "{url:?}");
        assert_eq!(s.query, row["query"].as_str().unwrap(), "{url:?}");
        assert_eq!(s.fragment, row["fragment"].as_str().unwrap(), "{url:?}");
        assert_eq!(s.hostname(), opt(&row["hostname"]), "hostname {url:?}");
        if row.get("port_error").is_some() {
            assert!(s.port().is_err(), "port {url:?}");
        } else {
            assert_eq!(
                s.port().unwrap().map(u64::from),
                row["port"].as_u64(),
                "port {url:?}"
            );
        }
        let p = pyurl::urlparse(url, "").unwrap();
        assert_eq!(p.params, row["params"].as_str().unwrap(), "{url:?}");
        assert_eq!(
            pyurl::urlunparse(&p),
            row["unparse"].as_str().unwrap(),
            "{url:?}"
        );
        assert_eq!(
            pyurl::urldefrag(url).unwrap().0,
            row["defrag"].as_str().unwrap(),
            "{url:?}"
        );
    }
}

#[test]
fn urljoin_and_absolute_link_match_python() {
    let golden = fixture("pyurl-golden.json");
    for row in golden["join"].as_array().unwrap() {
        let (base, href) = (row["base"].as_str().unwrap(), row["href"].as_str().unwrap());
        assert_eq!(
            pyurl::urljoin(base, href).ok(),
            opt(&row["out"]),
            "urljoin({base:?}, {href:?})"
        );
    }
    let mut joins = std::collections::HashMap::new();
    for row in golden["absolute_link"].as_array().unwrap() {
        let (base, href) = (row["base"].as_str().unwrap(), row["href"].as_str().unwrap());
        let want = opt(&row["out"]);
        assert_eq!(
            pyurl::absolute_link(base, href),
            want,
            "absolute_link({base:?}, {href:?})"
        );
        let join = joins
            .entry(base.to_string())
            .or_insert_with(|| BaseJoin::new(base));
        let stripped = la_commu_core::pystr::strip(href);
        if !stripped.is_empty() {
            assert_eq!(
                join.absolute_link(stripped),
                want,
                "BaseJoin({base:?}, {href:?})"
            );
        }
    }
}

#[test]
fn query_helpers_match_python() {
    let golden = fixture("pyurl-golden.json");
    let pairs = |v: &Value| -> Vec<(String, String)> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p[0].as_str().unwrap().to_string(),
                    p[1].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    for row in golden["qsl"].as_array().unwrap() {
        let qs = row["in"].as_str().unwrap();
        assert_eq!(pyurl::parse_qsl(qs, true), pairs(&row["blank"]), "{qs:?}");
        assert_eq!(
            pyurl::parse_qsl(qs, false),
            pairs(&row["noblank"]),
            "{qs:?}"
        );
    }
    for row in golden["unquote"].as_array().unwrap() {
        let s = row["in"].as_str().unwrap();
        assert_eq!(pyurl::unquote(s), row["out"].as_str().unwrap());
        assert_eq!(pyurl::unquote_plus(s), row["plus"].as_str().unwrap());
    }
    for row in golden["quote_plus"].as_array().unwrap() {
        assert_eq!(
            pyurl::quote_plus(row["in"].as_str().unwrap()),
            row["out"].as_str().unwrap()
        );
    }
    for row in golden["urlencode"].as_array().unwrap() {
        let p = pairs(&row["in"]);
        assert_eq!(
            pyurl::urlencode(p.iter().map(|(a, b)| (a.as_str(), b.as_str()))),
            row["out"].as_str().unwrap()
        );
    }
}

const BASES: [&str; 5] = [
    "https://en.wikipedia.org/wiki/Page",
    "https://www.studio.example.com/careers/",
    "https://studio.example.com/a//b/c;p?q=1#f",
    "http://x.com",
    "https://x.com/dir/",
];

fn synthetic_hrefs() -> Vec<String> {
    let mut v: Vec<String> = [
        "#top",
        "#",
        "/",
        "/a/b?x=1#f",
        "/a/./b",
        "/a/../b",
        "/a?",
        "/a?#f",
        "jobs/1",
        "jobs/",
        "jobs?x",
        "jobs?",
        "./x",
        "../x",
        "a//b",
        "?page=2",
        "//cdn.x.com/a",
        "//cdn.x.com",
        "//cdn.x.com?#",
        "///x",
        "HTTPS://Upper.example.com/A",
        "https://a.com",
        "https://a.com?x=1",
        "https://a.com/p?",
        "https://a.com/p?#f",
        "http://a.com/x#y",
        "http://a.com/x",
        "http://a.com/x?",
        "mailto:x@y.z",
        "javascript:void(0)",
        "ftp://x/y",
        "tel:+33",
        "2fa:x",
        "a b:c",
        "a/b:c",
        "c:\\x",
        "https:x",
        "https:/x",
        "https:///x",
        "http:///x",
        "https://[::1]/x",
        "https://a.com/x;p",
        "x;y",
        "wiki/A_(b)",
        "/wiki/Caf%C3%A9",
        "/wiki/Café",
        "https://ex.com/ü?k=v w",
        "data:text/html,x",
        "https://a.com/x?#",
        "é/x",
        ".hidden",
        "...",
        "a/.",
        "a/..",
        "https://a\u{ff0f}b.com/",
        "//a\u{ff0f}b.com/",
        "//[::1]:8/x",
        "Https://x.com/a#",
        "x?y?z#w#v",
        "/a b",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for i in 0..50 {
        v.push(format!("/jobs/{i}?ref=list&pos={i}"));
        v.push(format!("job-{i}.html#apply"));
    }
    v
}

/// The href universe of the differential tests: the fixture, the synthetic list and, when they
/// are downloaded, every link of the benchmark pages; sorted and deduplicated.
fn href_universe() -> Vec<String> {
    let mut hrefs = strings(&fixture("hrefs.json"));
    hrefs.extend(synthetic_hrefs());
    // The benchmark pages, when downloaded (`npm run bench` fetches them).
    let pages = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../bench/pages");
    if let Ok(dir) = std::fs::read_dir(&pages) {
        for entry in dir.flatten() {
            if entry.path().extension().is_some_and(|e| e == "html") {
                let body = std::fs::read(entry.path()).unwrap();
                let input = la_commu_core::extract::PageInput {
                    body: &body,
                    media_type: "text/html",
                    charset: None,
                    final_url: "https://en.wikipedia.org/wiki/Page",
                    source_url: "https://en.wikipedia.org/wiki/Page",
                };
                let limits = la_commu_core::extract::Limits {
                    max_links: usize::MAX / 2,
                    max_hrefs: usize::MAX,
                    max_kept_tags: usize::MAX,
                    max_scanned_tags: usize::MAX,
                    ..la_commu_core::extract::Limits::DEFAULT
                };
                let out = la_commu_core::extract::extract(&input, &limits);
                hrefs.extend(out.links);
            }
        }
    }
    hrefs.sort();
    hrefs.dedup();
    hrefs
}

#[test]
fn basejoin_fast_paths_equal_the_full_port() {
    let hrefs = href_universe();
    let mut diffs = Vec::new();
    for base in BASES {
        let join = BaseJoin::new(base);
        for h in &hrefs {
            let h = la_commu_core::pystr::strip(h);
            if h.is_empty() {
                continue;
            }
            let fast = join.absolute_link(h);
            let slow = pyurl::absolute_link(base, h);
            if fast != slow {
                diffs.push(format!(
                    "base={base} href={h:?} fast={fast:?} slow={slow:?}"
                ));
            }
        }
    }
    assert!(hrefs.len() > 8000);
    assert!(
        diffs.is_empty(),
        "{} differences:\n{}",
        diffs.len(),
        diffs
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// `openai_client.build_links_section`, line by line, on the reference helpers.
fn python_links_section(
    links: &[String],
    source_url: &str,
    labels: &std::collections::HashMap<&str, &str>,
) -> String {
    use la_commu_core::{links as l, pystr};
    let source_host = l::site_host(source_url);
    let mut candidates: Vec<&str> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for link in links {
        let link = pystr::strip(link);
        if link.is_empty() || seen.contains(link) || pystr::char_len(link) > l::MAX_LINK_CHARS {
            continue;
        }
        let lower = link.to_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://"))
            || l::site_host(link).is_empty()
        {
            continue;
        }
        seen.insert(link);
        candidates.push(link);
    }
    let preferred = candidates
        .iter()
        .filter(|c| l::looks_like_job_link(c, &source_host));
    let others = candidates
        .iter()
        .filter(|c| !l::looks_like_job_link(c, &source_host));
    let mut lines: Vec<String> = Vec::new();
    let mut size = pystr::char_len(l::LINKS_SECTION_HEADER);
    for link in preferred.chain(others) {
        let label = labels
            .get(link)
            .map(|x| pystr::collapse_whitespace(x))
            .unwrap_or_default();
        let line = if label.is_empty() {
            format!("- {link}\n")
        } else {
            format!("- {link}{}{label}\n", l::LINK_LABEL_SEPARATOR)
        };
        if lines.len() >= l::MAX_PROMPT_LINKS
            || size + pystr::char_len(&line) > l::MAX_LINKS_SECTION_CHARS
        {
            break;
        }
        size += pystr::char_len(&line);
        lines.push(line);
    }
    if lines.is_empty() {
        return String::new();
    }
    format!("{}{}", l::LINKS_SECTION_HEADER, lines.concat())
}

/// The extractor's job-link test and the indexed links section (no hash map, no set) against
/// the reference implementations, on every link the bases give for the href universe.
#[test]
fn fast_job_link_rule_and_indexed_section_match_the_reference() {
    use la_commu_core::links;
    let hrefs = href_universe();
    let mut all: Vec<String> = Vec::new();
    for base in BASES {
        let join = BaseJoin::new(base);
        all.extend(
            hrefs
                .iter()
                .filter_map(|h| join.absolute_link(la_commu_core::pystr::strip(h))),
        );
    }
    // Raw hrefs too: relative ones, other schemes, odd hosts, whitespace around them.
    all.extend(hrefs.iter().cloned());
    all.extend(
        [
            "  https://x.com/a ",
            "https://x.com/a",
            "\u{3000}https://y.com/job\u{a0}",
            "HTTPS://WWW.X.COM/Careers",
            "http://www./x",
            "https://user@www.x.com:8080/apply",
        ]
        .map(String::from),
    );
    let sources = [
        "https://en.wikipedia.org/wiki/Page",
        "https://www.studio.example.com/careers/",
        "https://X.com/",
        "https://jobs.lever.co/studio",
        "not a url",
    ];
    for src in sources {
        let host = links::site_host(src);
        for l in &all {
            assert_eq!(
                links::looks_like_job_link_fast(l, &host),
                links::looks_like_job_link(l, &host),
                "link {l:?} source {src}"
            );
        }
    }
    let mut distinct = all.clone();
    distinct.sort();
    distinct.dedup();
    for src in sources {
        for (n, chunk) in distinct.chunks(97).enumerate() {
            let labels: Vec<Option<String>> = (0..chunk.len())
                .map(|i| (i % 3 != 0).then(|| format!(" label\t{n} {i}  ")))
                .collect();
            let map: std::collections::HashMap<&str, &str> = chunk
                .iter()
                .zip(&labels)
                .filter_map(|(l, lab)| lab.as_deref().map(|lab| (l.as_str(), lab)))
                .collect();
            let reference = python_links_section(chunk, src, &map);
            let generic = links::build_links_section(chunk.iter().map(String::as_str), src, |l| {
                map.get(l).copied()
            });
            assert_eq!(generic, reference, "chunk {n} source {src}");
            assert_eq!(
                links::build_links_section_indexed(chunk, &labels, src),
                reference,
                "chunk {n} source {src}"
            );
        }
    }
}

/// The extractor decides the job-link rule from a joined link's prefix and href slice; it must
/// equal the rule on the built link, for every base, href and source.
#[test]
fn joined_job_rule_equals_the_rule_on_the_built_link() {
    use la_commu_core::links;
    let hrefs = href_universe();
    let sources = [
        "https://en.wikipedia.org/wiki/Page",
        "https://www.studio.example.com/careers/",
        "https://X.com/",
        "https://jobs.lever.co/studio",
        "http://x.com/jobs",
    ];
    let mut checked = 0usize;
    for base in BASES {
        let join = BaseJoin::new(base);
        for src in sources {
            let host = links::site_host(src);
            let rule = links::JoinedJobRule::new(&join, &host);
            for h in &hrefs {
                let h = la_commu_core::pystr::strip(h);
                if h.is_empty() {
                    continue;
                }
                let Some(joined) = join.join(h) else { continue };
                let (prefix, slice) = join.parts(&joined);
                let built = format!("{prefix}{slice}");
                assert_eq!(join.into_link(joined.clone()), built);
                assert_eq!(
                    rule.looks_like_job_link(&join, &joined),
                    links::looks_like_job_link(&built, &host),
                    "base {base} href {h:?} source {src}"
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 100_000);
}
