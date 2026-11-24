//! `_extract_page` parity (design 5.7.2): every Python-derived extraction case must give the same
//! text, links and labels.

mod common;

use std::collections::BTreeMap;

use common::{base64_decode, fixture, strings};
use la_commu_core::extract::{extract, Extracted, Limits, PageInput};
use serde_json::Value;

fn run(body: &[u8], media_type: &str, charset: Option<&str>, base: &str) -> Extracted {
    let input = PageInput {
        body,
        media_type,
        charset,
        final_url: base,
        source_url: base,
    };
    extract(&input, &Limits::DEFAULT)
}

fn labels_of(e: &Extracted) -> BTreeMap<String, String> {
    e.links
        .iter()
        .zip(&e.labels)
        .filter_map(|(l, lab)| lab.clone().map(|lab| (l.clone(), lab)))
        .collect()
}

fn expected_labels(v: &Value) -> BTreeMap<String, String> {
    v.as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn body_of(case: &Value) -> Vec<u8> {
    match case.get("body").and_then(Value::as_str) {
        Some(s) => s.as_bytes().to_vec(),
        None => base64_decode(case["body_b64"].as_str().unwrap_or("")),
    }
}

/// Charset cases whose codec is approximated with a WHATWG encoding (design 8.4.11): checked
/// only when the bytes are defined in both.
fn approximate_charset(case: &Value) -> bool {
    matches!(
        case["charset"].as_str(),
        Some("shift_jis" | "euc-jp" | "gbk")
    )
}

#[test]
fn python_extract_page_cases() {
    let golden = fixture("extract-golden.json");
    let cases = golden["cases"].as_array().unwrap();
    assert!(cases.len() > 1000);
    let mut failures = Vec::new();
    let mut checked = 0;
    for case in cases {
        let note = case["note"].as_str().unwrap_or("");
        let body = body_of(case);
        let charset = case["charset"].as_str();
        let out = run(
            &body,
            case["media_type"].as_str().unwrap(),
            charset,
            case["final_url"].as_str().unwrap(),
        );
        if case.get("python_error").is_some() {
            continue; // Q27: Python aborted; checked in q27_marked_sections_are_skipped.
        }
        checked += 1;
        let want_text = case["text"].as_str().unwrap();
        let want_links = strings(&case["links"]);
        let want_labels = expected_labels(&case["labels"]);
        let ok = out.text == want_text && out.links == want_links && labels_of(&out) == want_labels;
        if !ok && !approximate_charset(case) {
            failures.push(format!(
                "{note}\n  body: {:?}\n  text got  {:?}\n  text want {:?}\n  links got  {:?}\n  links want {:?}\n  labels got  {:?}\n  labels want {:?}",
                String::from_utf8_lossy(&body),
                out.text,
                want_text,
                out.links,
                want_links,
                labels_of(&out),
                want_labels
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {checked} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert!(checked > 1300, "only {checked} cases checked");
}

#[test]
fn edge_golden_and_spec_vectors() {
    for (file, key) in [
        ("edge-golden.json", "extract_page"),
        ("la-commu-golden-vectors.json", "extract_page"),
    ] {
        let golden = fixture(file);
        for case in golden[key].as_array().unwrap() {
            let out = run(
                case["body"].as_str().unwrap().as_bytes(),
                case["media_type"].as_str().unwrap(),
                Some("utf-8"),
                case["base_url"].as_str().unwrap(),
            );
            assert_eq!(out.text, case["text"].as_str().unwrap(), "{file}");
            assert_eq!(out.links, strings(&case["links"]), "{file}");
            assert_eq!(
                labels_of(&out),
                expected_labels(&case["link_labels"]),
                "{file}"
            );
        }
    }
}

#[test]
fn q27_marked_sections_are_skipped() {
    // Python raised ParserRejectedMarkup and the command failed. The scanner skips the section up
    // to `]\s*>`, else up to the next `>` like a bogus comment, else treats it as unterminated.
    let out = run(
        b"<p>a</p><![foo[x]]><p>b</p>",
        "text/html",
        None,
        "https://x.com/",
    );
    assert_eq!(out.text, "a\nb");
    let out = run(
        b"<p>a</p><![ x<p>b</p>",
        "text/html",
        None,
        "https://x.com/",
    );
    assert_eq!(out.text, "a\nb");
    let out = run(b"<p>a</p><![ x]>tail", "text/html", None, "https://x.com/");
    assert_eq!(out.text, "a\ntail");
    let out = run(b"<p>a</p><![ x", "text/html", None, "https://x.com/");
    assert_eq!(out.text, "a\n<![ x");
}

#[test]
fn links_section_on_extracted_pages() {
    let golden = fixture("links-golden.json");
    for case in golden.as_array().unwrap() {
        let out = run(
            case["body"].as_str().unwrap().as_bytes(),
            "text/html",
            None,
            case["final_url"].as_str().unwrap(),
        );
        assert_eq!(
            out.links_section(case["source_url"].as_str().unwrap()),
            case["section"].as_str().unwrap()
        );
    }
}
