//! The isolate warm-up (design 5.5, D12): `#[event(start)]` runs [`run`] so V8 compiles the hot
//! paths before the first request. Pure `core` code: no clock, no randomness, no I/O.
//!
//! In order: the 64 KB synthetic extraction and its links section; the text prompt and the
//! OpenAI request body; a canned 3-job Responses body through the response parser and
//! `_extract_jobs`; the post-processing, `normalize_url`, the job keys and `from_dict`; the job
//! and summary embeds as JSON.

use crate::config::OpenAiConfig;
use crate::extract::{self, synthetic, Limits, PageInput};
use crate::io::{Level, Logger};
use crate::jobs::{self, JobPosting};
use crate::{embeds, history, messages, openai, prompts};

/// A logger that drops everything (the warm-up must not log).
struct Silent;

impl Logger for Silent {
    fn enabled(&self, _level: Level) -> bool {
        false
    }

    fn log(&self, _level: Level, _message: &str) {}
}

/// Runs the warm-up and returns a value derived from every step (so none is optimized away).
pub fn run() -> usize {
    // 1. Extraction of the 64 KB synthetic page with a LinkedIn base (the class check runs on
    //    every tag), and its links section.
    let page = synthetic::warmup_page(synthetic::WARMUP_BYTES);
    let source = synthetic::WARMUP_BASE;
    let extracted = extract::extract(
        &PageInput {
            body: page.as_bytes(),
            media_type: "text/html",
            charset: Some("utf-8"),
            final_url: source,
            source_url: source,
        },
        &Limits::DEFAULT,
    );
    let section = extracted.links_section(source);
    let mut checksum =
        extracted.text.len() + extracted.links.len() + section.len() + extracted.kept_tags;
    // 2. The text prompt and the request body.
    let prompt = prompts::text_prompt(source, &extracted.text, &section);
    let config = OpenAiConfig {
        api_key: String::new(),
        model: crate::config::DEFAULT_MODEL.to_string(),
        image_model: crate::config::DEFAULT_MODEL.to_string(),
        temperature: None,
        reasoning_effort: None,
        base_url: crate::config::OPENAI_DEFAULT_BASE_URL.to_string(),
    };
    checksum += prompts::text_request(&config, &prompt).len();
    checksum += prompts::image_request(&config, &prompts::image_prompt(source), source).len();
    // 3. A canned Responses body, the response parser and `_extract_jobs`.
    let body = openai::canned_response_body();
    let text = openai::finish_success(&Silent, Some("application/json"), body.as_bytes())
        .unwrap_or_default();
    let mut found = openai::extract_jobs(&text).jobs;
    // 4. Post-processing, `normalize_url`, the keys and `from_dict`.
    let links: Vec<&str> = extracted.https_links();
    let warnings = jobs::post_process_page_jobs(&mut found, source, |l| links.contains(&l));
    checksum += warnings.len();
    let mut posted = Vec::new();
    for item in &found {
        let job = JobPosting::from_map(item);
        checksum += history::build_job_key(&job).len() + history::build_legacy_key(&job).len();
        checksum += history::normalize_url(&job.job_url).len();
        // 5. The job embed and its channel payload.
        let embed = embeds::job_embed(&job);
        checksum += embeds::channel_post(&embed, "lc0-0").len();
        posted.push(messages::summary_line(
            &job.job_title,
            &job.company_name,
            "0",
        ));
    }
    let issues = vec![messages::partial_page(source)];
    let summary = embeds::summary_embed(&posted, &issues);
    checksum += embeds::edit_original(&summary).len();
    checksum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_up_runs_and_reaches_every_step() {
        let a = run();
        assert!(a > 10_000, "{a}");
        assert_eq!(a, run(), "the warm-up is deterministic");
        // Step 3 produces the canned jobs, step 4 post-processes them.
        let body = openai::canned_response_body();
        let text =
            openai::finish_success(&Silent, Some("application/json"), body.as_bytes()).unwrap();
        assert_eq!(openai::extract_jobs(&text).jobs.len(), 3);
    }
}
