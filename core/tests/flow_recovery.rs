//! Recovery paths through the queue simulator: a duplicate finalize that finds the request busy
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
