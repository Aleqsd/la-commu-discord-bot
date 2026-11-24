//! The isolate warm-up (design 5.5, D12): `#[event(start)]` runs [`run`] so V8 compiles the
//! extraction path before the first request. Pure `core` code: no clock, no randomness, no I/O.
//!
//! Design 5.5 lists five steps: (1) the 64 KB synthetic extraction and its links section, (2) the
//! text prompt and the OpenAI request bodies, (3) a canned Responses body through the response
//! parser and `_extract_jobs`, (4) the post-processing, the job keys and `from_dict`, (5) the job
//! and summary embeds as JSON. [`run_full`] runs all five through the calls phase 2 and finalize
//! make; [`run`], the start-up default, runs steps 1 and 2.
//!
//! Why the default stops after step 2: gate 5.7.1 caps the warm-up at 5 ms, and design 5.5 relies
//! on that cap (if start-up CPU is billed to the first invocation, the warm-up plus phase 1 must
//! still fit in 10 ms). Measured cold (fresh V8 process, `wasm-opt -O3`, median of 15), steps 1-2
//! cost about 4.1 ms and steps 3-5 add about 3.6 ms, nearly all of it Liftoff compiling about
//! 95 KB of function bodies (serde_json's `Value` parser and printer, the B-tree map, the URL
//! normalization, `from_dict`, the embeds); once compiled, each of steps 3-5 runs in under
//! 0.05 ms. The extraction is the work that must not also pay its compilation inside the 10 ms
//! of an invocation; phase 2 and finalize, which run steps 3-5, do little else. Edge gate
//! 5.7.4 d decides with real `cpuTime` whether `glue::start` calls [`run_full`] instead
//! (`docs/operations.md`).

use rustc_hash::FxHashSet;
use serde_json::Value;

use crate::config::{OpenAiConfig, DEFAULT_MODEL, OPENAI_DEFAULT_BASE_URL};
use crate::extract::{self, synthetic, Extracted, Limits, PageInput};
use crate::io::{Level, Logger};
use crate::jobs::{self, JobPosting};
use crate::{embeds, history, messages, openai, prompts};

/// `MAX_JOBS_PER_SOURCE` at its default, for step 4's cap.
const MAX_JOBS_PER_SOURCE: usize = 50;
/// The nonce step 5 puts in the channel posts (the shape of `finalize_post`'s nonces).
const WARMUP_NONCE: &str = "lc0-0";

/// A logger that drops everything: the warm-up never logs.
struct Silent;

impl Logger for Silent {
    fn enabled(&self, _level: Level) -> bool {
        false
    }

    fn log(&self, _level: Level, _message: &str) {}
}

/// The start-up warm-up: steps 1 and 2. Returns a value derived from every step, so none of them
/// is optimized away.
pub fn run() -> usize {
    extraction_and_requests().0
}

/// Design 5.5 in full: steps 1 to 5. Returns a value derived from every step.
pub fn run_full() -> usize {
    let (checksum, extracted) = extraction_and_requests();
    checksum.wrapping_add(later_steps(&extracted).checksum())
}

/// Steps 1 and 2: the extraction of the 64 KB synthetic page with a LinkedIn base (the class
/// check runs on every tag) and its links section, then the text prompt and both request bodies.
fn extraction_and_requests() -> (usize, Extracted) {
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
    let prompt = prompts::text_prompt(source, &extracted.text, &section);
    let config = OpenAiConfig {
        api_key: String::new(),
        model: DEFAULT_MODEL.to_string(),
        image_model: DEFAULT_MODEL.to_string(),
        temperature: None,
        reasoning_effort: None,
        base_url: OPENAI_DEFAULT_BASE_URL.to_string(),
    };
    checksum += prompts::text_request(&config, &prompt).len();
    checksum += prompts::image_request(&config, &prompts::image_prompt(source), source).len();
    (checksum, extracted)
}

/// What steps 3 to 5 produced (the tests check that each step ran).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct LaterSteps {
    /// Step 3: jobs `_extract_jobs` found in the canned answer.
    parsed: usize,
    /// Step 4: post-processing warnings, the bytes of the jobs as stored, the history keys.
    warnings: usize,
    stored_bytes: usize,
    keys: usize,
    /// Step 5: bytes of the channel posts and of the summary edit.
    post_bytes: usize,
    summary_bytes: usize,
}

impl LaterSteps {
    fn checksum(&self) -> usize {
        self.parsed
            + self.warnings
            + self.stored_bytes
            + self.keys
            + self.post_bytes
            + self.summary_bytes
    }
}

/// Steps 3 to 5, with the calls of `parse_phase` (response, `_extract_jobs`, cap,
/// post-processing, the jobs as JSON) and of `finalize_post` (the jobs read back, `from_dict`,
/// the lookup keys, the job embeds and channel posts, the summary edit).
fn later_steps(extracted: &Extracted) -> LaterSteps {
    let source = synthetic::WARMUP_BASE;
    let mut out = LaterSteps::default();
    // 3. A canned Responses body, the response parser and `_extract_jobs`.
    let body = openai::canned_response_body();
    let text = openai::finish_success(&Silent, Some("application/json"), body.as_bytes())
        .unwrap_or_default();
    let mut found = openai::extract_jobs(&text).jobs;
    out.parsed = found.len();
    // 4. The cap, the post-processing (`normalize_url` through the shared-link checks), the jobs
    //    as `/source_done` stores them and as finalize reads them, `from_dict` and the keys.
    jobs::cap_jobs(&mut found, MAX_JOBS_PER_SOURCE);
    let links: FxHashSet<&str> = extracted.https_links().into_iter().collect();
    out.warnings = jobs::post_process_page_jobs(&mut found, source, |l| links.contains(l)).len();
    let stored = serde_json::to_string(&found).unwrap_or_default();
    out.stored_bytes = stored.len();
    let values: Vec<Value> = serde_json::from_str(&stored).unwrap_or_default();
    // 5. The job embeds, their channel posts and the summary edit.
    let mut posted = Vec::with_capacity(values.len());
    for value in &values {
        let job = JobPosting::from_dict(value);
        out.keys += history::lookup_keys(&job).len();
        let embed = embeds::job_embed(&job);
        out.post_bytes += embeds::channel_post(&embed, WARMUP_NONCE).len();
        posted.push(messages::summary_line(
            &job.job_title,
            &job.company_name,
            "0",
        ));
    }
    let issues = [messages::partial_page(source)];
    let summary = embeds::summary_embed(&posted, &issues);
    out.summary_bytes = embeds::edit_original(&summary).len();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_up_warm_up_runs_steps_1_and_2_deterministically() {
        let a = run();
        assert_eq!(a, run(), "the warm-up is deterministic");
        // Step 1 alone (the extractor warm-up) is part of it; step 2 adds the request bodies.
        let extraction = synthetic::warm_up_extractor();
        assert!(a > extraction + 10_000, "{a} vs {extraction}");
    }

    #[test]
    fn full_warm_up_reaches_steps_3_to_5() {
        let (_, extracted) = extraction_and_requests();
        let later = later_steps(&extracted);
        // Step 3: the canned answer holds 3 jobs.
        assert_eq!(later.parsed, 3, "{later:?}");
        // Step 4: the jobs are stored and read back, and each one has a history key.
        assert!(later.stored_bytes > 500, "{later:?}");
        assert!(later.keys >= 3, "{later:?}");
        // Step 5: one channel post per job and the summary edit.
        assert!(later.post_bytes > 3 * 200, "{later:?}");
        assert!(later.summary_bytes > 100, "{later:?}");
        let full = run_full();
        assert_eq!(full, run_full(), "the full warm-up is deterministic");
        assert_eq!(full, run().wrapping_add(later.checksum()));
    }

    #[test]
    fn full_warm_up_follows_the_flows() {
        // The values step 4 stores are the post-processed jobs, as `parse_phase` sends them.
        let (_, extracted) = extraction_and_requests();
        let body = openai::canned_response_body();
        let text =
            openai::finish_success(&Silent, Some("application/json"), body.as_bytes()).unwrap();
        let mut found = openai::extract_jobs(&text).jobs;
        let links: FxHashSet<&str> = extracted.https_links().into_iter().collect();
        jobs::post_process_page_jobs(&mut found, synthetic::WARMUP_BASE, |l| links.contains(l));
        let stored = serde_json::to_string(&found).unwrap();
        assert_eq!(later_steps(&extracted).stored_bytes, stored.len());
        // Every job gets a channel post that Discord's JSON parser accepts.
        let values: Vec<Value> = serde_json::from_str(&stored).unwrap();
        for value in &values {
            let job = JobPosting::from_dict(value);
            let post = embeds::channel_post(&embeds::job_embed(&job), WARMUP_NONCE);
            let parsed: Value = serde_json::from_str(&post).unwrap();
            assert_eq!(parsed["nonce"], WARMUP_NONCE, "{post}");
        }
    }
}
