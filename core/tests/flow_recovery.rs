//! Recovery paths through the queue simulator: a hand-off lost after `/source_done` is re-sent by
//! the redelivery (design 2.4, m5, P10), and a duplicate finalize that finds the request busy
//! waits in new messages instead of spending its retries (2.6, F6, F10).

mod common;

use common::world::*;
use la_commu_core::flow::Disposition;
use la_commu_core::io::{HttpMethod, QueueApi, QueueName};
use la_commu_core::queue_msg::Message;
use serde_json::{json, Value};

const POSTER: &str = "https://cdn.example.com/p.png";

/// Delivers, now, the first queued message whose body contains every needle.
fn deliver_matching(w: &World, needles: &[&str]) -> Disposition {
    {
        let mut pending = w.queues.pending.borrow_mut();
        let q = pending
            .iter_mut()
            .find(|q| needles.iter().all(|n| q.body.contains(n)))
            .expect("no such message");
        q.due_ms = 0;
    }
    w.step().unwrap().1
}

fn job(title: &str, team: &str, url: &str) -> Value {
    json!({"job_title": title, "company_name": "Pixel Forge", "team": team, "job_url": url})
}

#[test]
fn claims_lost_after_source_done_are_resent_by_the_redelivery() {
    // Phase 2 of A records it and claims C; sending C's fetch fails. The redelivery stops at
    // `/source_start` ("ended") and re-sends C from there, so C is fetched and posted at once.
    let w = World::new();
    let a = "https://a.example.com/jobs";
    let b = "https://b.example.com/jobs";
    let c = "https://c.example.com/jobs";
    for (u, team) in [(a, "art"), (b, "dev"), (c, "art")] {
        w.serve_html(u, "<main><p>Jobs here</p></main>");
        w.openai.on(
            u,
            vec![openai_jobs(json!([job("Artist", team, &format!("{u}/1"))]))],
        );
    }
    let (id, reply) = w.post(&format!("{a} {b} {c}"));
    assert_eq!(reply["type"], 5);
    deliver_matching(&w, &["\"t\":\"fetch\"", "\"idx\":0"]);
    w.queues.fail_next.set(1);
    let d = deliver_matching(&w, &["\"t\":\"parse\"", "\"idx\":0"]);
    assert!(matches!(d, Disposition::Retry { .. }));
    let t0 = w.clock.now();
    w.drain_until(t0 + 2 * 60_000);
    assert!(w.pages.urls().iter().any(|u| u == c));
    assert!(w.logs.contains(&format!(
        "📨 Re-sending 1 claimed source(s) of request {id}"
    )));
    assert_eq!(w.state(&id), "closed");
    assert_eq!(w.posted_keys().len(), 3);
    let summary = w.last_patch().expect("a summary")["embeds"][0].clone();
    assert_eq!(summary["title"], "📬 Job posting summary");
    assert_eq!(summary["fields"][0]["value"], "3");
}

#[test]
fn finalize_lost_after_source_done_is_resent_by_the_redelivery() {
    // A one-page preview whose finalize send fails after `/source_done`: the redelivery re-sends
    // it, and the preview arrives in seconds instead of at the 13-minute timer.
    let w = World::new();
    let a = "https://a.example.com/jobs";
    w.serve_html(a, "<main><p>Jobs here</p></main>");
    w.openai.push(openai_jobs(json!([job(
        "Env Artist",
        "art",
        "https://a.example.com/jobs/1"
    )])));
    let (id, _) = w.preview(a);
    let t0 = w.clock.now();
    deliver_matching(&w, &["\"t\":\"fetch\"", "\"idx\":0"]);
    w.queues.fail_next.set(1);
    let d = deliver_matching(&w, &["\"t\":\"parse\"", "\"idx\":0"]);
    assert!(matches!(d, Disposition::Retry { .. }));
    w.drain_until(t0 + 60_000);
    assert!(w.logs.contains(&format!(
        "📨 Re-sending 0 claimed source(s) and the finalize of request {id}"
    )));
    assert_eq!(w.state(&id), "closed");
    let patches = w.discord.patches();
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0]["embeds"][0]["title"], "🧪 Job preview");
    // One OpenAI call: the redelivery stopped at `/source_start`.
    assert_eq!(w.openai.requests.borrow().len(), 1);
}

#[test]
fn a_busy_finalize_waits_without_spending_its_retries() {
    // A duplicate finalize arrives while a long dispatch holds the lease (Discord asks for 70 s
    // after every post, so 10 jobs take about 12 minutes). Retrying it would dead-letter it
    // twice and the DLQ would close the request under the dispatcher; checking again in new
    // messages lets the dispatcher post every job and send the summary.
    let w = World::new();
    let jobs: Vec<Value> = (0..10)
        .map(|i| {
            job(
                &format!("Job {i}"),
                "art",
                &format!("https://jobs.example.com/{i}"),
            )
        })
        .collect();
    let mut replies = Vec::new();
    for _ in 0..10 {
        replies.push(discord_json(
            429,
            json!({"message": "You are being rate limited.", "retry_after": 70.0, "global": false}),
        ));
        replies.push(discord_json(200, json!({"id": "1", "channel_id": "1"})));
    }
    w.discord
        .script(HttpMethod::Post, "/channels/1/messages", replies);
    w.openai.push(openai_jobs(Value::Array(jobs)));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    // The source phase, then the first finalize: it takes the lease and continues later.
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"t\":\"parse\""))
    {
        w.step();
    }
    deliver_matching(&w, &["\"t\":\"finalize\""]);
    assert_eq!(w.state(&id), "dispatching");
    // A second finalize (a timer re-enqueue, the interim race, a duplicate source_done...).
    run(
        &w.clock,
        w.queues.send(
            QueueName::Dispatch,
            vec![Message::finalize(&id).outgoing(0)],
        ),
    )
    .unwrap();
    w.drain();
    assert_eq!(w.state(&id), "closed");
    assert_eq!(w.posted_keys().len(), 10);
    let summary = w.last_patch().expect("a summary")["embeds"][0].clone();
    assert_eq!(summary["title"], "📬 Job posting summary");
    assert_eq!(summary["fields"][0]["value"], "10");
    assert!(
        w.logs
            .count("is being finalized elsewhere; checking again in 60s")
            >= 5
    );
    assert!(!w.logs.contains("🪦"));
    // Every finalize delivery was acked: nothing reached the DLQ.
    assert!(w
        .deliveries
        .borrow()
        .iter()
        .all(|(_, attempts)| *attempts == 1));
}
