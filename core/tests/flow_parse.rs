//! F5, source phase 2: link rules on page jobs, OpenAI outcomes, per-source retries and the
//! per-source job cap (CLI-12..14, 18, 23, 26, 30, 31, P12, Q9, Q24, B1).

mod common;

use common::world::*;
use la_commu_core::io::{Level, TransportError};
use la_commu_core::queue_msg::Message;
use serde_json::{json, Value};

const CAREERS: &str = "https://studio.example.com/careers";
const POSTER: &str = "https://cdn.example.com/p.png";

/// Runs the source messages (fetch/parse) only.
fn run_sources(w: &World) {
    loop {
        let next_is_source = {
            let pending = w.queues.pending.borrow();
            pending.iter().min_by_key(|q| q.due_ms).is_some_and(|q| {
                q.body.contains("\"t\":\"fetch\"") || q.body.contains("\"t\":\"parse\"")
            })
        };
        if !next_is_source {
            break;
        }
        w.step();
    }
}

/// The jobs recorded for source `idx` of `rid`.
fn jobs_of(w: &World, rid: &str, idx: u32) -> Vec<Value> {
    let text = w.store.text(&format!(
        "SELECT jobs FROM sources WHERE request_id = '{rid}' AND idx = {idx}"
    ));
    serde_json::from_str(&text).unwrap()
}

fn issues_of(w: &World, rid: &str, idx: u32) -> Vec<String> {
    serde_json::from_str(&w.store.text(&format!(
        "SELECT issues FROM sources WHERE request_id = '{rid}' AND idx = {idx}"
    )))
    .unwrap()
}

fn field(jobs: &[Value], key: &str) -> Vec<Value> {
    jobs.iter().map(|j| j[key].clone()).collect()
}

fn card_details(w: &World) -> String {
    let p = w.last_patch().unwrap();
    p["embeds"][0]["fields"]
        .as_array()
        .unwrap()
        .last()
        .map(|f| f["value"].as_str().unwrap().to_string())
        .unwrap_or_default()
}

#[test]
fn shared_apply_link_points_to_page() {
    // CLI-12: two jobs share an on-site apply link (not a page link): both get the page.
    let w = World::new();
    w.serve_html(
        CAREERS,
        "<main><p>Jobs</p><a href=\"/about\">About</a></main>",
    );
    w.openai.push(openai_jobs(json!([
        {"job_title": "A", "team": "art", "job_url": "https://studio.example.com/apply"},
        {"job_title": "B", "team": "art", "job_url": "https://studio.example.com/apply"}
    ])));
    let (id, _) = w.post(CAREERS);
    run_sources(&w);
    let jobs = jobs_of(&w, &id, 0);
    assert_eq!(field(&jobs, "job_url"), [json!(CAREERS), json!(CAREERS)]);
    assert_eq!(field(&jobs, "shared_link"), [json!(true), json!(true)]);
    assert_eq!(field(&jobs, "source_url"), [json!(CAREERS), json!(CAREERS)]);
    assert!(w.logs.contains("🔗 'A' shared link https://studio.example.com/apply with other jobs from https://studio.example.com/careers; using the page instead"));
    w.drain();
    assert_eq!(w.discord.posts("1").len(), 2);
}

#[test]
fn unrelated_shared_link_reset() {
    // CLI-13: one LinkedIn job given to three jobs (one with a tracking id) is reset.
    let w = World::new();
    let li = "https://www.linkedin.com/jobs/view/4012345678";
    let li_tracked = "https://www.linkedin.com/jobs/view/4012345678?trackingId=abc";
    let level = "https://jobs.lever.co/studio/level-designer";
    w.serve_html(CAREERS, &format!("<p>Jobs</p><a href=\"{li}\">x</a><a href=\"{li_tracked}\">y</a><a href=\"{level}\">z</a>"));
    w.openai.push(openai_jobs(json!([
        {"job_title": "A", "job_url": li}, {"job_title": "B", "job_url": li},
        {"job_title": "C", "job_url": li_tracked}, {"job_title": "D", "job_url": level}
    ])));
    let (id, _) = w.post(CAREERS);
    run_sources(&w);
    let jobs = jobs_of(&w, &id, 0);
    assert_eq!(
        field(&jobs, "job_url"),
        [json!(CAREERS), json!(CAREERS), json!(CAREERS), json!(level)]
    );
    assert_eq!(
        field(&jobs, "shared_link"),
        [json!(true), json!(true), json!(true), json!(false)]
    );
}

#[test]
fn single_job_keeps_link() {
    // CLI-14: a LinkedIn post page linking a LinkedIn job: the single job keeps that link.
    let w = World::new();
    let post = "https://www.linkedin.com/posts/studio_hiring-123";
    let job_link = "https://www.linkedin.com/jobs/view/4099";
    w.serve_html(
        post,
        &format!("<article><p>We hire</p><a href=\"{job_link}\">Apply</a></article>"),
    );
    w.openai.push(openai_jobs(
        json!([{"job_title": "A", "job_url": job_link}]),
    ));
    let (id, _) = w.post(post);
    run_sources(&w);
    let jobs = jobs_of(&w, &id, 0);
    assert_eq!(field(&jobs, "job_url"), [json!(job_link)]);
    assert_eq!(field(&jobs, "shared_link"), [json!(false)]);
}

#[test]
fn page_jobs_get_validated_links() {
    // CLI-18: an evil host falls back to the page; a subdomain is kept; source_url is the page.
    let w = World::new();
    w.serve_html(CAREERS, "<p>Jobs</p>");
    w.openai.push(openai_jobs(json!([
        {"job_title": "A", "job_url": "https://evil.example.net/login", "source_url": "https://x"},
        {"job_title": "B", "job_url": "https://jobs.studio.example.com/b"}
    ])));
    let (id, _) = w.post(&format!("see {CAREERS}"));
    run_sources(&w);
    let jobs = jobs_of(&w, &id, 0);
    assert_eq!(
        field(&jobs, "job_url"),
        [json!(CAREERS), json!("https://jobs.studio.example.com/b")]
    );
    assert_eq!(field(&jobs, "source_url"), [json!(CAREERS), json!(CAREERS)]);
}

#[test]
fn page_links_are_kept() {
    // CLI-26: a link on the page is kept; one not on the page falls back to the page.
    let w = World::new();
    w.serve_html(
        CAREERS,
        "<p>Jobs</p><a href=\"https://jobs.lever.co/studio/123\">Senior</a>",
    );
    w.openai.push(openai_jobs(json!([
        {"job_title": "A", "job_url": "https://jobs.lever.co/studio/123"},
        {"job_title": "B", "job_url": "https://jobs.lever.co/studio/999"}
    ])));
    let (id, _) = w.post(CAREERS);
    run_sources(&w);
    assert_eq!(
        field(&jobs_of(&w, &id, 0), "job_url"),
        [json!("https://jobs.lever.co/studio/123"), json!(CAREERS)]
    );
}

#[test]
fn retryable_failure_is_retried_then_reported() {
    // CLI-23, D9: tries at +60 s and +180 s, then STR-06 with `retryable`, and STR-08b.
    let w = World::new();
    for _ in 0..6 {
        w.openai.push(Err(TransportError::timeout("timed out")));
    }
    let (id, _) = w.post(&format!("image: {POSTER}"));
    w.drain();
    let tries: Vec<(u8, u32)> = w
        .queues
        .sent_with_delay()
        .into_iter()
        .filter_map(|(m, d)| match m {
            Message::Parse { attempt, .. } => Some((attempt, d)),
            _ => None,
        })
        .collect();
    assert_eq!(tries, [(1, 0), (2, 60), (3, 180)]);
    assert_eq!(w.openai.requests.borrow().len(), 6);
    assert!(w.logs.contains(&format!(
        "⏳ Retrying {POSTER} in 60s (attempt 2/3): APITimeoutError"
    )));
    assert!(w.logs.contains(&format!(
        "⏳ Retrying {POSTER} in 180s (attempt 3/3): APITimeoutError"
    )));
    assert!(w.logs.contains(
        "🚫 OpenAI request failed (APITimeoutError, retryable=True): Request timed out."
    ));
    let details = card_details(&w);
    assert!(details.contains(&format!(
        "OpenAI request failed (APITimeoutError) for {POSTER}"
    )));
    assert!(details.contains("OpenAI was unavailable for part of this request (3 attempts per link): run /jobbot post again later for the links above."));
    assert!(!details.contains("Couldn't parse job details"));
    assert_eq!(
        w.store.int(&format!(
            "SELECT retryable FROM sources WHERE request_id = '{id}'"
        )),
        1
    );
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn retry_then_success() {
    let w = World::new();
    w.openai.push(openai_status(503));
    w.openai.push(openai_status(503));
    w.openai
        .push(openai_jobs(json!([{"job_title": "A", "team": "art"}])));
    w.post(&format!("image: {POSTER}"));
    w.drain();
    assert_eq!(w.discord.posts("1").len(), 1);
    let summary = w.last_patch().unwrap();
    assert_eq!(
        summary["embeds"][0]["fields"],
        json!([{"name": "Jobs Posted", "value": "1", "inline": true}])
    );
}

#[test]
fn bad_request_not_retried() {
    // CLI-30: a 400 is reported once, without the retry note.
    let w = World::new();
    w.openai.push(openai_status(400));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    w.drain();
    assert_eq!(w.openai.requests.borrow().len(), 1);
    let details = card_details(&w);
    assert_eq!(
        details,
        format!("OpenAI request failed (BadRequestError) for {POSTER}")
    );
    assert!(w.logs.contains("🚫 OpenAI request failed (BadRequestError, retryable=False): Error code: 400 - {'error': {'message': 'boom', 'type': 'x', 'param': None, 'code': None}}"));
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn truncated_posts_nothing_from_url() {
    // CLI-31 and Q9: a truncated page answer posts nothing; the image job is posted.
    let w = World::new();
    w.serve_html(CAREERS, "<p>Jobs</p>");
    w.openai.on(
        "following page copy",
        vec![openai_raw(200, json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"},
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "{\"jobs\": [{\"job_title\": \"Should not appear\"}]"}]}]}))],
    );
    w.openai.on(
        "image capture",
        vec![openai_jobs(
            json!([{"job_title": "Animator", "company_name": "S", "team": "art"}]),
        )],
    );
    w.post(&format!("{CAREERS} image: {POSTER}"));
    w.drain();
    let summary = w.last_patch().unwrap()["embeds"][0].clone();
    assert!(summary["description"]
        .as_str()
        .unwrap()
        .contains("Animator"));
    assert!(!summary.to_string().contains("Should not appear"));
    let notes = summary["fields"].as_array().unwrap().last().unwrap()["value"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(notes, format!("OpenAI response was truncated (max_output_tokens) for {CAREERS}; nothing was posted from it."));
    assert!(w
        .logs
        .contains("⚠️ OpenAI response incomplete, discarding it: reason='max_output_tokens'"));
}

#[test]
fn empty_answers_and_failed_responses() {
    // Q24: `{"jobs": []}` is STR-10 (page) or STR-11 (image); a failed response is STR-06.
    let w = World::new();
    w.serve_html(CAREERS, "<p>Jobs</p>");
    w.openai
        .on("following page copy", vec![openai_jobs(json!([]))]);
    w.openai.on("image capture", vec![openai_raw(200, json!({"status": "failed", "error": {"code": "invalid_image_url", "message": "bad image"}}))]);
    let (id, _) = w.post(&format!("{CAREERS} image: {POSTER}"));
    run_sources(&w);
    assert_eq!(
        issues_of(&w, &id, 0),
        [format!("Couldn't parse job details from {CAREERS}")]
    );
    assert_eq!(
        issues_of(&w, &id, 1),
        [format!(
            "OpenAI request failed (ResponseFailed) for {POSTER}"
        )]
    );
    assert!(w.logs.contains("📭 OpenAI reported no job postings"));
    assert!(w
        .logs
        .contains("🚫 OpenAI response failed: code='invalid_image_url' message='bad image'"));
    let w = World::new();
    w.openai.push(openai_ok("Sorry, I cannot help."));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    run_sources(&w);
    assert_eq!(
        issues_of(&w, &id, 0),
        [format!(
            "Couldn't parse job details from the image {POSTER}"
        )]
    );
    assert!(w.logs.at(Level::Warning).iter().any(|l| l.starts_with(
        "⚠️ No JSON payload detected in OpenAI response (preview: Sorry, I cannot help....)"
    )));
}

#[test]
fn preview_never_retries_through_the_queue() {
    // P12: a preview makes one try (with the SDK's single retry inside it).
    let w = World::new();
    w.openai.push(openai_status(500));
    w.openai.push(openai_status(500));
    let (id, _) = w.preview(&format!("image: {POSTER}"));
    w.drain();
    assert_eq!(w.openai.requests.borrow().len(), 2);
    assert_eq!(
        w.queues
            .sent_messages()
            .iter()
            .filter(|m| matches!(m, Message::Parse { attempt: 2, .. }))
            .count(),
        0
    );
    let details = card_details(&w);
    assert_eq!(
        details,
        format!("OpenAI request failed (InternalServerError) for {POSTER}")
    );
    // No STR-08b in preview.
    assert_eq!(
        w.store.int(&format!(
            "SELECT retryable FROM sources WHERE request_id = '{id}'"
        )),
        1
    );
}

#[test]
fn per_source_job_cap() {
    // B1: MAX_JOBS_PER_SOURCE keeps the first N, with STR-N12 and a WARNING.
    let w = World::with_config(test_config(&[("MAX_JOBS_PER_SOURCE", "2")]));
    w.openai.push(openai_jobs(
        json!([{"job_title": "A"}, {"job_title": "B"}, {"job_title": "C"}]),
    ));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    run_sources(&w);
    assert_eq!(jobs_of(&w, &id, 0).len(), 2);
    assert_eq!(
        issues_of(&w, &id, 0),
        [format!(
            "Only the first 2 jobs from {POSTER} were processed; 1 extra job(s) were ignored."
        )]
    );
    assert!(w
        .logs
        .contains(&format!("✂️ Kept 2 of 3 jobs from {POSTER}")));
    assert!(w
        .logs
        .contains(&format!("📦 Parsed 2 job(s) from image {POSTER}")));
}

#[test]
fn image_request_shape_and_logs() {
    let w = World::new();
    w.openai.push(openai_jobs(
        json!([{"job_title": "A", "job_url": "http://not-https.example/x"}]),
    ));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    run_sources(&w);
    let body = &w.openai.bodies()[0];
    assert_eq!(body["model"], "gpt-6.1-terra");
    assert_eq!(body["store"], false);
    assert_eq!(
        body["input"][1]["content"][1],
        json!({"type": "input_image", "image_url": POSTER})
    );
    assert_eq!(
        w.openai.requests.borrow()[0].url,
        "https://api.openai.com/v1/responses"
    );
    assert_eq!(w.openai.requests.borrow()[0].timeout_ms, 120_000);
    assert_eq!(field(&jobs_of(&w, &id, 0), "job_url"), [json!(POSTER)]);
    assert!(w.logs.contains(&format!("🖼️ Parsing job image: {POSTER}")));
    assert!(w.logs.contains("🤖 OpenAI responded with "));
}

#[test]
fn job_links_are_checked_against_the_original_url() {
    // Q25 kept: page links come from the final URL, the same-site rule uses the original URL.
    let w = World::new();
    let short = "https://short.example/x";
    w.pages
        .serve(short, redirect(301, "https://careers.studio.com/jobs"));
    w.serve_html(
        "https://careers.studio.com/jobs",
        "<p>Jobs</p><a href=\"/jobs/1\">One</a>",
    );
    w.openai.push(openai_jobs(json!([
        {"job_title": "A", "job_url": "https://careers.studio.com/jobs/1"},
        {"job_title": "B", "job_url": "https://careers.studio.com/other"}
    ])));
    let (id, _) = w.post(short);
    run_sources(&w);
    let jobs = jobs_of(&w, &id, 0);
    assert_eq!(
        field(&jobs, "job_url"),
        [json!("https://careers.studio.com/jobs/1"), json!(short)]
    );
    assert_eq!(field(&jobs, "source_url"), [json!(short), json!(short)]);
    assert!(w.openai.prompts()[0].contains(&format!(
        "Source URL: {short}
"
    )));
}
