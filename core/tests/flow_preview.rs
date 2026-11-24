//! F7: the preview (spec §3.5): raw-team routing (Q2), the lines, `Jobs Found`, the routing
//! lookup with its cache fallback (P12), the summary-stage abandon and Q9.

mod common;

use common::world::*;
use la_commu_core::io::HttpMethod;
use serde_json::{json, Value};

const POSTER: &str = "https://cdn.example.com/p.png";

fn preview_embed(w: &World) -> Value {
    w.last_patch().unwrap()["embeds"][0].clone()
}

#[test]
fn preview_lines_use_the_raw_team() {
    // Q2 and the probed example of spec §3.5 (teams design, Dev, audio; config {art:1, dev:2}).
    let w = World::new();
    w.openai.push(openai_jobs(json!([
        {"job_title": "Designer", "company_name": "S", "team": "design"},
        {"job_title": "Coder", "company_name": "S", "team": "Dev"},
        {"job_title": "Audio", "company_name": "S", "team": "audio"},
        {"job_title": "Artist", "company_name": "S", "team": "game_design"}
    ])));
    let (id, _) = w.preview(&format!("image: {POSTER}"));
    w.drain();
    let e = preview_embed(&w);
    assert_eq!(e["title"], "🧪 Job preview");
    assert_eq!(e["color"], 5793266);
    assert_eq!(
        e["description"],
        format!(
            "• Designer @ S → design (unmapped)\n  Source: {POSTER}\n• Coder @ S → <#2>\n  Source: {POSTER}\n• Audio @ S → audio (unmapped)\n  Source: {POSTER}\n• Artist @ S → id:3\n  Source: {POSTER}"
        )
    );
    assert_eq!(
        e["fields"],
        json!([{"name": "Jobs Found", "value": "4", "inline": true}])
    );
    // Nothing posted, nothing recorded.
    assert!(w.discord.all_posts().is_empty());
    assert!(w.posted_keys().is_empty());
    assert!(w.logs.contains(&format!(
        "📚 jobbot preview result interaction {id}: jobs=4 issues=0"
    )));
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn routing_lookup_falls_back_to_the_cache() {
    // P12: when the channel list fails, verified cache rows decide; none → nothing found.
    let w = World::new();
    w.discord.script(
        HttpMethod::Get,
        "/guilds/123/channels",
        (0..5).map(|_| discord_text(500, "x")).collect(),
    );
    w.openai.push(openai_jobs(
        json!([{"job_title": "Coder", "company_name": "S", "team": "dev"}]),
    ));
    w.preview(&format!("image: {POSTER}"));
    w.drain();
    assert!(preview_embed(&w)["description"]
        .as_str()
        .unwrap()
        .contains("→ id:2"));
    // With a verified dev route in the cache.
    let w = World::new();
    w.openai.push(openai_jobs(
        json!([{"job_title": "Coder", "company_name": "S", "team": "dev"}]),
    ));
    w.post(&format!("image: {POSTER}"));
    w.drain();
    w.discord.script(
        HttpMethod::Get,
        "/guilds/123/channels",
        (0..5).map(|_| discord_text(500, "x")).collect(),
    );
    w.openai.push(openai_jobs(
        json!([{"job_title": "Coder", "company_name": "S", "team": "dev"}]),
    ));
    w.preview("image: https://cdn.example.com/other.png");
    w.drain();
    assert!(preview_embed(&w)["description"]
        .as_str()
        .unwrap()
        .contains("→ <#2>"));
}

#[test]
fn preview_no_jobs_card_and_q9() {
    // ERR-1 `Preview failed`; Q9: the truncation note says "nothing was posted" in preview too.
    let w = World::new();
    w.openai.push(openai_raw(
        200,
        json!({"status": "incomplete", "incomplete_details": {"reason": "content_filter"}}),
    ));
    w.preview(&format!("image: {POSTER}"));
    w.drain();
    let e = preview_embed(&w);
    assert_eq!(e["title"], "⚠️ Preview failed");
    assert_eq!(e["fields"][0]["value"], format!("OpenAI response was truncated (content_filter) for {POSTER}; nothing was posted from it."));
    assert!(w.logs.contains(
        "📝 Job preview produced no results: OpenAI response was truncated (content_filter)"
    ));
}

#[test]
fn preview_abandons_at_the_summary_stage() {
    // 2.6: a preview still collecting at 13 minutes abandons with STR-N2p and finalizes.
    let w = World::new();
    w.openai
        .push(openai_jobs(json!([{"job_title": "Late", "team": "art"}])));
    let (id, _) = w.preview(&format!("image: {POSTER}"));
    for q in w.queues.pending.borrow_mut().iter_mut() {
        if q.body.contains("\"parse\"") {
            q.due_ms = START_MS + 20 * 60_000;
        }
    }
    w.drain();
    let patches = w.discord.patches();
    assert_eq!(patches.len(), 1);
    let e = &patches[0]["embeds"][0];
    assert_eq!(e["title"], "⚠️ Preview failed");
    assert_eq!(
        e["fields"][0]["value"],
        format!("Processing did not finish in time for {POSTER}.")
    );
    assert!(w.logs.contains(&format!(
        "⏰ Request {id}: 1 source(s) did not finish by the summary deadline"
    )));
    // The late message ended at source_start: no OpenAI call.
    assert!(w.openai.requests.borrow().is_empty());
}

#[test]
fn preview_shows_jobs_found_beyond_the_first_100() {
    let w = World::with_config(test_config(&[("MAX_JOBS_PER_SOURCE", "60")]));
    let jobs = |n: usize| {
        Value::Array(
            (0..n)
                .map(|i| json!({"job_title": format!("J{i}"), "company_name": "C", "team": "art"}))
                .collect(),
        )
    };
    w.openai.on("a.png", vec![openai_jobs(jobs(60))]);
    w.openai.on("b.png", vec![openai_jobs(jobs(60))]);
    w.preview("image: https://cdn.example.com/a.png image: https://cdn.example.com/b.png");
    w.drain();
    let e = preview_embed(&w);
    assert_eq!(
        e["fields"][0],
        json!({"name": "Jobs Found", "value": "120", "inline": true})
    );
    assert!(e["description"].as_str().unwrap().chars().count() <= 4096);
}
