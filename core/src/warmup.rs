//! The isolate warm-up (design 5.5, D12): `#[event(start)]` runs [`run`] so V8 compiles the
//! extraction path before the first request. Pure `core` code: no clock, no randomness, no I/O.
//!
//! It runs steps 1 and 2 of design 5.5: the 64 KB synthetic extraction with its links section,
//! then the text prompt and the OpenAI request bodies. Steps 3-5 (response parsing and
//! `_extract_jobs`, post-processing and the job keys, the embeds) are left out: gate 5.7.1 caps
//! the warm-up at 5 ms, and measured cold (fresh V8 process, `wasm-opt -O3`, median of 15) the
//! steps cost 4.0 ms (step 1), +0.3 ms (step 2) and about +3.5 ms (steps 3-5), almost all of it
//! first-run compilation (each of steps 3-5 runs in under 0.05 ms once compiled). The extraction
//! is the work that must not also pay its compilation inside the 10 ms of an invocation; the
//! phase-2 and dispatch invocations that run steps 3-5 do little else.

use crate::config::OpenAiConfig;
use crate::extract::{self, synthetic, Limits, PageInput};
use crate::prompts;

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
    // 2. The text prompt and the request bodies.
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
    checksum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_up_runs_both_steps_deterministically() {
        let a = run();
        assert_eq!(a, run(), "the warm-up is deterministic");
        // Step 1 alone (the extractor warm-up) is part of it; step 2 adds the request bodies.
        let extraction = synthetic::warm_up_extractor();
        assert!(a > extraction + 10_000, "{a} vs {extraction}");
    }
}
