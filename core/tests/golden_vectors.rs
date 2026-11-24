//! Spec golden vectors (`la-commu-golden-vectors.json`, generated from the Python bot): every
//! group not covered by `reference_golden.rs` and `extract_golden.rs`, byte-exact.
//! Groups here: `normalize_url` (48), `job_keys` (9), `https_url_validation` (23),
//! `resolve_page_job_url` (20), `resolve_image_job_url` (5), `sanitize_team` (35),
//! `job_from_dict` (8), `extract_jobs` (33), `trim` (8).

mod common;

use common::{fixture, strings};
use la_commu_core::embeds::trim;
use la_commu_core::history::{
    build_job_key, build_legacy_key, legacy_normalize_url, normalize_url,
};
use la_commu_core::jobs::{
    https_url, py_str, resolve_image_job_url, resolve_page_job_url, JobPosting,
};
use la_commu_core::openai::extract_jobs;
use la_commu_core::teams::sanitize_team;
use serde_json::Value;

fn group(name: &str, expected: usize) -> Vec<Value> {
    let golden = fixture("la-commu-golden-vectors.json");
    let cases = golden[name].as_array().unwrap().clone();
    assert_eq!(cases.len(), expected, "{name}");
    cases
}

/// Every group of the file is consumed by some test (this file, `reference_golden.rs` or
/// `extract_golden.rs`).
#[test]
fn every_group_is_consumed() {
    let golden = fixture("la-commu-golden-vectors.json");
    let mut names: Vec<&String> = golden.as_object().unwrap().keys().collect();
    names.sort();
    assert_eq!(
        names,
        [
            "build_links_section",
            "extract_jobs",
            "extract_page",
            "https_url_validation",
            "job_from_dict",
            "job_keys",
            "normalize_url",
            "reference_parsing",
            "resolve_image_job_url",
            "resolve_page_job_url",
            "sanitize_team",
            "trim"
        ]
    );
    let total: usize = golden
        .as_object()
        .unwrap()
        .values()
        .map(|v| v.as_array().unwrap().len())
        .sum();
    assert_eq!(total, 208);
}

#[test]
fn normalize_url_vectors() {
    // HIS-01..02 and Appendix A.
    for case in group("normalize_url", 48) {
        let input = case["in"].as_str().unwrap_or("");
        assert_eq!(
            normalize_url(input),
            case["normalize_url"].as_str().unwrap(),
            "{input:?}"
        );
        assert_eq!(
            legacy_normalize_url(input),
            case["legacy_normalize_url"].as_str().unwrap(),
            "{input:?}"
        );
    }
}

#[test]
fn job_keys_vectors() {
    // HIS-03..06, K1-K9.
    for case in group("job_keys", 9) {
        // The generator builds the dataclass directly (no `from_dict` defaults).
        let j = &case["job"];
        let mut job = JobPosting::from_dict(&serde_json::json!({}));
        job.job_title = j["job_title"].as_str().unwrap().to_string();
        job.company_name = j["company_name"].as_str().unwrap().to_string();
        job.job_url = j["job_url"].as_str().unwrap().to_string();
        job.source_url = j["source_url"].as_str().map(str::to_string);
        job.shared_link = j["shared_link"].as_bool().unwrap();
        assert_eq!(
            build_job_key(&job),
            case["build_job_key"].as_str().unwrap(),
            "{case}"
        );
        assert_eq!(
            build_legacy_key(&job),
            case["build_legacy_key"].as_str().unwrap(),
            "{case}"
        );
    }
}

#[test]
fn https_url_validation_vectors() {
    for case in group("https_url_validation", 23) {
        assert_eq!(
            https_url(Some(&case["in"])),
            case["out"].as_str().map(str::to_string),
            "{case}"
        );
    }
}

#[test]
fn resolve_page_job_url_vectors() {
    // CLI-15, CLI-16.
    for case in group("resolve_page_job_url", 20) {
        let links = strings(&case["page_links"]);
        let out = resolve_page_job_url(
            Some(&case["candidate"]),
            case["source_url"].as_str().unwrap(),
            |l| links.iter().any(|p| p == l),
        );
        assert_eq!(out, case["out"].as_str().unwrap(), "{case}");
    }
}

#[test]
fn resolve_image_job_url_vectors() {
    // CLI-17.
    for case in group("resolve_image_job_url", 5) {
        let out = resolve_image_job_url(
            Some(&case["candidate"]),
            case["source_ref"].as_str().unwrap(),
        );
        assert_eq!(out, case["out"].as_str().unwrap(), "{case}");
    }
}

#[test]
fn sanitize_team_vectors() {
    // UTL-03.
    for case in group("sanitize_team", 35) {
        let input = case["in"].as_str().unwrap_or("");
        assert_eq!(
            sanitize_team(input),
            case["out"].as_str().unwrap(),
            "{input:?}"
        );
    }
}

#[test]
fn job_from_dict_vectors() {
    // MOD-01..04, including `45000.0` and the legacy aliases.
    for case in group("job_from_dict", 8) {
        assert_eq!(
            JobPosting::from_dict(&case["in"]).to_value(),
            case["out"],
            "{case}"
        );
    }
}

#[test]
fn extract_jobs_vectors() {
    // OAI-01..09, 19, 20.
    for case in group("extract_jobs", 33) {
        let input = case["in"].as_str().unwrap();
        let jobs: Vec<Value> = extract_jobs(input)
            .jobs
            .into_iter()
            .map(Value::Object)
            .collect();
        assert_eq!(Value::Array(jobs), case["out"], "{input:?}");
    }
}

#[test]
fn trim_vectors() {
    // FMT-03.
    for case in group("trim", 8) {
        let value = match &case["value"] {
            Value::Null => String::new(),
            other => py_str(other),
        };
        let limit = usize::try_from(case["limit"].as_u64().unwrap()).unwrap();
        assert_eq!(trim(&value, limit), case["out"].as_str().unwrap(), "{case}");
    }
}
