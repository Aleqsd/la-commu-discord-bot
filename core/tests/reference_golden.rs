//! Spec golden vectors (`la-commu-golden-vectors.json`): `reference_parsing` (13) and
//! `build_links_section` (3); UTL-01/02, OAI-25..32 link rules.

mod common;

use common::{fixture, strings};
use la_commu_core::reference::{self, SourceKind};
use la_commu_core::{links, pystr};

#[test]
fn reference_parsing_vectors() {
    let golden = fixture("la-commu-golden-vectors.json");
    let cases = golden["reference_parsing"].as_array().unwrap();
    assert_eq!(cases.len(), 13);
    for case in cases {
        let text = case["reference"].as_str().unwrap();
        let max = usize::try_from(case["max_urls"].as_u64().unwrap()).unwrap();
        let stripped = pystr::strip(text);
        assert_eq!(
            reference::extract_urls(stripped),
            strings(&case["extract_urls"]),
            "{text:?}"
        );
        assert_eq!(
            reference::extract_image_urls(stripped),
            strings(&case["extract_image_urls"]),
            "{text:?}"
        );
        let plan = reference::plan(text, max);
        let pages: Vec<String> = plan
            .sources
            .iter()
            .filter(|s| s.kind == SourceKind::Page)
            .map(|s| s.url.clone())
            .collect();
        let images: Vec<String> = plan
            .sources
            .iter()
            .filter(|s| s.kind == SourceKind::Image)
            .map(|s| s.url.clone())
            .collect();
        assert_eq!(
            pages,
            strings(&case["page_urls_in_processing_order"]),
            "{text:?}"
        );
        assert_eq!(
            images,
            strings(&case["image_urls_in_processing_order"]),
            "{text:?}"
        );
        assert_eq!(
            plan.pre_issues().first().cloned(),
            case["cap_issue"].as_str().map(str::to_string),
            "{text:?}"
        );
        let idx: Vec<u32> = plan.sources.iter().map(|s| s.idx).collect();
        assert_eq!(
            idx,
            (0..u32::try_from(plan.sources.len()).unwrap()).collect::<Vec<_>>()
        );
    }
}

#[test]
fn build_links_section_vectors() {
    let golden = fixture("la-commu-golden-vectors.json");
    let cases = golden["build_links_section"].as_array().unwrap();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let links_in = strings(&case["links"]);
        let labels = case["labels"].as_object().unwrap();
        let out = links::build_links_section(
            links_in.iter().map(String::as_str),
            case["source_url"].as_str().unwrap(),
            |l| labels.get(l).and_then(|v| v.as_str()),
        );
        assert_eq!(out, case["out"].as_str().unwrap());
    }
}

#[test]
fn host_keys_and_caps() {
    let plan = reference::plan("https://Jobs.Lever.co/a https://jobs.lever.co/b image: https://cdn.x.com/p.png https://[bad", 20);
    let keys: Vec<&str> = plan.sources.iter().map(|s| s.host_key.as_str()).collect();
    assert_eq!(keys, ["jobs.lever.co", "jobs.lever.co", "https://[bad", ""]);
    let many: String = (0..60).map(|i| format!("https://a.com/{i} ")).collect();
    let plan = reference::plan(&many, 50);
    assert_eq!(plan.sources.len(), 50);
    assert_eq!(
        plan.pre_issues(),
        ["Only the first 50 URLs were processed; 10 extra URL(s) were ignored."]
    );
    let plan = reference::plan(&many, 20);
    assert_eq!(plan.sources.len(), 20);
    assert_eq!(plan.sources[19].url, "https://a.com/19");
}
