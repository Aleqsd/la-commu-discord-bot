//! Recovery paths through the queue simulator: a hand-off lost after `/source_done` is re-sent by
//! the redelivery (design 2.4, m5, P10), a duplicate finalize that finds the request busy waits
//! in new messages instead of spending its retries (2.6, F6, F10), a continuation owns its lease
//! (F6), and dead or crashed timers still end collection and free the summary (F9, F10).

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::world::*;
use futures_util::future::join;
use la_commu_core::flow::{self, ConsumerQueue, Disposition, MessageMeta};
use la_commu_core::io::{HttpMethod, QueueApi, QueueName, Timer};
use la_commu_core::queue_msg::{Message, TimerStage, VERSION};
use la_commu_core::store_api::{
    PlanRequest, PlanResponse, StepRequest, StoreClient, TimerRequest, TimerResponse,
};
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

#[test]
fn dead_letters_of_other_finalizes_leave_a_live_dispatch_alone() {
    // F10: while a long dispatch holds the lease (Discord asks for 70 s after every post),
    // two finalize messages that carried no lease die. Each used to count toward the give-up,
    // so the second closed the request under the dispatcher: its last commit was refused and no
    // summary was sent. Now each gets one more try, and the dispatcher finishes.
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
    w.drain_for(200_000);
    for n in 0..2 {
        w.queues.pending.borrow_mut().push_back(Queued {
            queue: QueueName::Dispatch,
            body: Message::finalize(&id).outgoing(0).body,
            due_ms: w.clock.now() + n * 1_000,
            id: format!("dead-{n}"),
            attempts: 0,
            dlq: true,
        });
    }
    w.drain();
    assert_eq!(
        w.logs
            .count(&format!("🪦 Dead-lettered finalize for request {id}")),
        2
    );
    assert!(!w.logs.contains("🪦 Gave up"));
    assert_eq!(w.state(&id), "closed");
    let nonces: BTreeSet<String> = w
        .discord
        .all_posts()
        .iter()
        .filter(|p| p.get("nonce").is_some())
        .map(|p| p["nonce"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(nonces.len(), 10);
    assert_eq!(w.posted_keys().len(), 10);
    let summary = w.last_patch().expect("a summary")["embeds"][0].clone();
    assert_eq!(summary["fields"][0]["value"], "10");
}

/// A post of two jobs whose source phase ran, with its finalize replaced by a holder that
/// planned under `holder` (a dispatcher the test keeps alive by renewing its lease).
fn held_request(w: &World, holder: &str) -> String {
    w.openai.push(openai_jobs(json!([
        job("A", "art", "https://jobs.example.com/a"),
        job("B", "art", "https://jobs.example.com/b")
    ])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"t\":\"parse\""))
    {
        w.step();
    }
    w.queues
        .pending
        .borrow_mut()
        .retain(|q| !q.body.contains("\"t\":\"finalize\""));
    let ctx = w.ctx();
    let plan = run(
        &w.clock,
        StoreClient::new(&ctx.store).plan(&PlanRequest {
            rid: id.clone(),
            lease_id: holder.into(),
            max_jobs: 36,
            one_copy: true,
        }),
    )
    .unwrap();
    assert!(matches!(plan, PlanResponse::Ok(_)));
    id
}

/// The holder's step (renewing its lease).
fn renew(w: &World, id: &str, holder: &str) {
    let ctx = w.ctx();
    run(
        &w.clock,
        StoreClient::new(&ctx.store).step(&StepRequest {
            rid: id.into(),
            lease_id: holder.into(),
            ..StepRequest::default()
        }),
    )
    .unwrap();
}

/// The busy copies sent so far (finalizes carrying a `copy-` lease).
fn copies_sent(w: &World) -> usize {
    w.queues
        .sent_messages()
        .iter()
        .filter(|m| matches!(m, Message::Finalize { lease: Some(l), .. } if l.starts_with("copy-")))
        .count()
}

#[test]
fn busy_finalizes_keep_one_copy_waiting_while_the_holder_lives() {
    // F6 step 1: a finalize that finds the request busy sends a copy of itself to look again
    // later, without spending its retries. Every busy finalize sent its own, and every copy
    // delivered again (a lost ack, a send that reported an error after it went out, a kill
    // after the send) added one more, each polling while the holder lived: the copies of a
    // request open for long grew geometrically (the round-4 chaos runs reached 40,000
    // deliveries in about 2 hours). The Store keeps one copy waiting per request now: here four
    // other finalizes arrive (timers, duplicates: each sends a copy, the last one waits) and
    // every busy delivery's ack is lost once, for 10 minutes; the copies stay a few a minute.
    // Then the holder dies, and the waiting copy takes over and finishes the request with its
    // summary.
    let w = World::new();
    let id = held_request(&w, "holder");
    for n in 0..4 {
        w.queues.pending.borrow_mut().push_back(Queued {
            queue: QueueName::Dispatch,
            body: Message::finalize(&id).outgoing(0).body,
            due_ms: w.clock.now() + 1_000 * n,
            id: format!("extra-{n}"),
            attempts: 0,
            dlq: false,
        });
    }
    let end = w.clock.now() + 10 * 60_000;
    let mut renew_at = w.clock.now() + 60_000;
    let mut lost: BTreeSet<String> = BTreeSet::new();
    let mut most_waiting = 0;
    while w.clock.now() < end {
        let due = w.queues.pending.borrow().iter().map(|q| q.due_ms).min();
        if due.is_none_or(|d| d > renew_at) {
            w.clock.set(renew_at);
            renew(&w, &id, "holder");
            renew_at += 60_000;
            continue;
        }
        let (q, d) = w.step().unwrap();
        // Each busy delivery's ack is lost once: Queues delivers the message again 15 s later.
        if d == Disposition::Ack && lost.insert(q.id.clone()) {
            w.queues.pending.borrow_mut().push_back(Queued {
                due_ms: w.clock.now() + 15_000,
                ..q
            });
        }
        let waiting = w
            .queues
            .pending
            .borrow()
            .iter()
            .filter(|p| p.body.contains("\"lease\":\"copy-"))
            .count();
        most_waiting = most_waiting.max(waiting);
        assert!(
            copies_sent(&w) < 100,
            "copies multiply: {}",
            copies_sent(&w)
        );
    }
    assert_eq!(w.state(&id), "dispatching");
    assert!(w.discord.all_posts().is_empty());
    // A copy a minute, and one more each time a delivery comes back.
    assert!(copies_sent(&w) <= 30, "{} copies", copies_sent(&w));
    assert!(most_waiting <= 10, "{most_waiting} copies queued at once");
    // The holder dies: once its lease expired, the waiting copy finishes the request.
    w.drain();
    assert_eq!(w.state(&id), "closed");
    assert_eq!(w.discord.posts("1").len(), 2);
    let summary = w.last_patch().expect("a summary")["embeds"][0].clone();
    assert_eq!(summary["fields"][0]["value"], "2");
    assert_eq!(w.discord.patches().len(), 1);
}

#[test]
fn heavy_send_faults_keep_the_copies_of_a_busy_request_few() {
    // F6 step 1 + F10: six other finalizes arrive while a holder lives; every delivery's ack is
    // lost up to three times, and every third delivery's send reports an error after it went
    // out, for 20 minutes. Busy finalizes delivered five times die, and each delivery of their
    // dead letters (spared under the live lease) sends a retry with a lease of its own; every
    // delivery of every retry, busy, sent a copy that replaced the waiting one, and the copies
    // multiplied (the round-2.5 regression verifier's flood: 3,749 copies in 20 minutes, 515
    // queued at once). A retry waits for the waiting copy now, as a busy copy does: once the
    // six finalizes without a lease and their letters are gone (each of their deliveries sends
    // a copy), the copies stay a few a minute. Then the holder dies, and a waiting copy
    // finishes the request.
    let w = World::new();
    let id = held_request(&w, "holder");
    let t0 = w.clock.now();
    for n in 0..6 {
        w.queues.pending.borrow_mut().push_back(Queued {
            queue: QueueName::Dispatch,
            body: Message::finalize(&id).outgoing(0).body,
            due_ms: t0 + 10_000 * n,
            id: format!("extra-{n}"),
            attempts: 0,
            dlq: false,
        });
    }
    let end = t0 + 20 * 60_000;
    let mut renew_at = t0 + 60_000;
    let mut lost: BTreeMap<String, u32> = BTreeMap::new();
    let mut delivered = 0u64;
    let mut most_waiting = 0;
    let mut sent_at_10 = 0;
    while w.clock.now() < end {
        let due = w.queues.pending.borrow().iter().map(|q| q.due_ms).min();
        if due.is_none_or(|d| d > renew_at) {
            w.clock.set(renew_at);
            renew(&w, &id, "holder");
            renew_at += 60_000;
            continue;
        }
        let (q, d) = w.step().unwrap();
        delivered += 1;
        // The ack is lost (up to three times per message): Queues delivers it again 15 s later,
        // one more attempt toward its retries.
        if d == Disposition::Ack {
            let n = lost.entry(q.id.clone()).or_default();
            if *n < 3 {
                *n += 1;
                w.queues.pending.borrow_mut().push_back(Queued {
                    due_ms: w.clock.now() + 15_000,
                    ..q
                });
            }
        }
        if delivered.is_multiple_of(3) {
            w.queues.fail_after_next.set(1);
        }
        let waiting = w
            .queues
            .pending
            .borrow()
            .iter()
            .filter(|p| p.body.contains("\"lease\":\"copy-"))
            .count();
        if w.clock.now() >= t0 + 4 * 60_000 {
            most_waiting = most_waiting.max(waiting);
        }
        if w.clock.now() < t0 + 10 * 60_000 {
            sent_at_10 = copies_sent(&w);
        }
        assert!(
            copies_sent(&w) < 400,
            "copies multiply: {} sent, {waiting} queued",
            copies_sent(&w)
        );
    }
    w.queues.fail_after_next.set(0);
    assert_eq!(w.state(&id), "dispatching");
    assert!(w.discord.all_posts().is_empty());
    assert!(most_waiting <= 12, "{most_waiting} copies queued at once");
    let last_10 = copies_sent(&w) - sent_at_10;
    assert!(last_10 <= 100, "{last_10} copies in the last 10 minutes");
    assert!(copies_sent(&w) <= 200, "{} copies", copies_sent(&w));
    // The holder dies: once its lease expired, a waiting copy posts the two jobs and closes the
    // request (its 15-minute interaction token has expired, so the summary is only logged).
    w.drain();
    assert_eq!(w.state(&id), "closed");
    assert_eq!(w.discord.posts("1").len(), 2);
    assert!(w.logs.contains(&format!(
        "🧾 Summary for interaction {id} not delivered: posted=2 issues=0"
    )));
}

#[test]
fn dead_letters_delivered_again_do_not_multiply_the_retries_of_a_busy_request() {
    // F10 + F6 step 1: under very heavy faults most deliveries fail. Here every delivery of a
    // dead letter's retry loses its `/plan` answer (so each retry dies after five deliveries),
    // and every send of the DLQ consumer reports an error after it went out (so each dead
    // letter is delivered three times), while a holder lives and a copy waits. Each delivery
    // of each dead letter sent a retry, which only waited for that copy and died in turn: three
    // retries per letter, and the retries multiplied (the round-2.6 extreme fault rung reached
    // 4,496 deliveries of one request within 10 minutes). While the waiting copy covers a
    // retry, a spared letter gets none: the dead letter ends there. Then the holder dies, and
    // the waiting copy finishes the request.
    let w = World::new();
    let id = held_request(&w, "holder");
    let t0 = w.clock.now();
    // A busy finalize sends a copy; that copy, back while the holder lives, sends the next one:
    // the waiting copy's sender now carries a minted lease.
    w.queues.pending.borrow_mut().push_back(Queued {
        queue: QueueName::Dispatch,
        body: Message::finalize(&id).outgoing(0).body,
        due_ms: t0,
        id: "extra-0".into(),
        attempts: 0,
        dlq: false,
    });
    w.step().unwrap();
    renew(&w, &id, "holder");
    w.step().unwrap();
    // A dead letter of another busy copy reaches the DLQ.
    w.queues.pending.borrow_mut().push_back(Queued {
        queue: QueueName::Dispatch,
        body: Message::Finalize {
            v: VERSION,
            rid: id.clone(),
            lease: Some("copy-900".into()),
            stalls: 0,
        }
        .outgoing(0)
        .body,
        due_ms: w.clock.now(),
        id: "letter-0".into(),
        attempts: 0,
        dlq: true,
    });
    for _ in 0..2_000 {
        w.store
            .lose_answer_of
            .borrow_mut()
            .push("\"lease_id\":\"retry-".into());
    }
    let retries_sent = |w: &World| {
        w.queues
            .sent_messages()
            .iter()
            .filter(|m| matches!(m, Message::Finalize { lease: Some(l), .. } if l.starts_with("retry-")))
            .count()
    };
    let end = t0 + 10 * 60_000;
    let mut renew_at = w.clock.now() + 60_000;
    let mut letters = 0;
    while w.clock.now() < end {
        let next = w
            .queues
            .pending
            .borrow()
            .iter()
            .min_by_key(|q| q.due_ms)
            .map(|q| (q.due_ms, q.dlq));
        let Some((due, dlq)) = next else { break };
        if due > renew_at {
            w.clock.set(renew_at);
            renew(&w, &id, "holder");
            renew_at += 60_000;
            continue;
        }
        if dlq {
            letters += 1;
            w.queues.fail_after_next.set(1);
        }
        w.step().unwrap();
        w.queues.fail_after_next.set(0);
        assert!(
            retries_sent(&w) < 200,
            "retries multiply: {} sent",
            retries_sent(&w)
        );
    }
    assert!(retries_sent(&w) <= 3, "{} retries", retries_sent(&w));
    assert!(letters <= 3, "{letters} dead-letter deliveries");
    assert!(!w.logs.contains("🪦 Gave up"));
    w.store.lose_answer_of.borrow_mut().clear();
    // The holder dies: once its lease expired, the waiting copy finishes the request.
    w.drain();
    assert_eq!(w.state(&id), "closed");
    assert_eq!(w.discord.posts("1").len(), 2);
    let summary = w.last_patch().expect("a summary")["embeds"][0].clone();
    assert_eq!(summary["fields"][0]["value"], "2");
}

/// The lease of the last finalize sent.
fn last_sent_lease(w: &World) -> String {
    w.queues
        .sent_messages()
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Finalize { lease, .. } => lease.clone(),
            _ => None,
        })
        .expect("a finalize sent with a lease")
}

#[test]
fn a_sender_that_took_the_request_over_leaves_the_next_copy_to_wait() {
    // F6 step 1: the waiting copy's sender, a busy copy, could not send the copy (its send
    // failed before it went out), and the holder died. Delivered again once the lease expired,
    // the sender took the request over, then vanished (its plan answer lost, its later
    // deliveries dead and its dead letter dropped). The record still named the copy it never
    // sent, so another busy copy (left from an earlier chain) ended without one, and nothing
    // was left to finish the request before its 13-minute timer (the round-2.5 chaos
    // verifier's stale record). The sender planning gives the record up: that busy copy sends
    // one, which waits, takes the request over once the vanished sender's lease expired, and
    // sends the summary.
    let w = World::new();
    let id = held_request(&w, "holder");
    let t0 = w.clock.now();
    // The holder ends its chunk; it dies later with no message left (its lease runs out).
    let ctx = w.ctx();
    run(
        &w.clock,
        StoreClient::new(&ctx.store).step(&StepRequest {
            rid: id.clone(),
            lease_id: "holder".into(),
            flush: true,
            ..StepRequest::default()
        }),
    )
    .unwrap();
    for (name, lease, due) in [
        ("extra-a", None, 110_000),
        ("stray", Some("copy-777"), 200_000),
    ] {
        w.queues.pending.borrow_mut().push_back(Queued {
            queue: QueueName::Dispatch,
            body: Message::Finalize {
                v: VERSION,
                rid: id.clone(),
                lease: lease.map(str::to_string),
                stalls: 0,
            }
            .outgoing(0)
            .body,
            due_ms: t0 + due,
            id: name.into(),
            attempts: 0,
            dlq: false,
        });
    }
    // A finalize finds the request busy and sends a copy, due 10 s before the holder's lease
    // ends.
    let (q, d) = w.step().unwrap();
    assert_eq!((q.id.as_str(), d), ("extra-a", Disposition::Ack));
    let sender = last_sent_lease(&w);
    assert!(sender.starts_with("copy-"), "{sender}");
    let carries_sender = format!("\"lease\":\"{sender}\"");
    // The copy, still busy, is to send the next one; that send fails before it goes out.
    w.queues.fail_next.set(1);
    let (q, d) = w.step().unwrap();
    assert!(q.body.contains(&carries_sender), "{}", q.body);
    assert!(matches!(d, Disposition::Retry { .. }), "{d:?}");
    // The holder died: its lease ends. The sender, delivered again, takes the request over and
    // vanishes once its plan applied.
    w.store
        .lose_answer_of
        .borrow_mut()
        .push(format!("\"lease_id\":\"{sender}\","));
    let (q, d) = w.step().unwrap();
    assert!(q.body.contains(&carries_sender), "{}", q.body);
    assert!(matches!(d, Disposition::Retry { .. }), "{d:?}");
    assert_eq!(
        w.store
            .text(&format!("SELECT lease_id FROM requests WHERE id = '{id}'")),
        sender
    );
    w.queues
        .pending
        .borrow_mut()
        .retain(|q| !q.body.contains(&carries_sender));
    // The stray busy copy finds the request held by the vanished sender: it sends a copy, which
    // waits and takes over once that lease expired, all before the 13-minute timer.
    let (q, d) = w.step().unwrap();
    assert_eq!((q.id.as_str(), d), ("stray", Disposition::Ack));
    let waiting = w
        .queues
        .pending
        .borrow()
        .iter()
        .filter(|q| q.body.contains("\"lease\":\"copy-"))
        .count();
    assert_eq!(waiting, 1, "a copy waits for the vanished sender's lease");
    w.drain_until(t0 + 12 * 60_000);
    assert_eq!(w.state(&id), "closed");
    assert_eq!(w.discord.posts("1").len(), 2);
    let summary = w.last_patch().expect("a summary")["embeds"][0].clone();
    assert_eq!(summary["fields"][0]["value"], "2");
}

#[test]
fn a_dead_waiting_copy_leaves_the_wait_to_its_retry() {
    // F6 step 1 + F10: the request's waiting copy dies (every delivery of it fails, then its
    // dead letter comes with a new id). Its letter names its lease: the Store drops the record
    // and spares the letter under the holder's live lease, and its retry, busy, becomes the
    // waiting copy, so the request is still finished when the holder dies.
    let w = World::new();
    let id = held_request(&w, "holder");
    w.queues.pending.borrow_mut().push_back(Queued {
        queue: QueueName::Dispatch,
        body: Message::finalize(&id).outgoing(0).body,
        due_ms: w.clock.now(),
        id: "extra-0".into(),
        attempts: 0,
        dlq: false,
    });
    w.step().unwrap();
    let copy = w
        .queues
        .pending
        .borrow()
        .iter()
        .find(|q| q.body.contains("\"lease\":\"copy-"))
        .cloned()
        .expect("the waiting copy");
    let lease = copy
        .body
        .split("\"lease\":\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    for _ in 0..5 {
        w.store
            .fail_body
            .borrow_mut()
            .push(format!("\"lease_id\":\"{lease}\""));
    }
    // The copy's five deliveries fail (15 s apart); its dead letter comes with a new id.
    while !w.queues.pending.borrow().iter().any(|q| q.dlq) {
        renew(&w, &id, "holder");
        w.step().unwrap();
    }
    {
        let mut pending = w.queues.pending.borrow_mut();
        let letter = pending.iter_mut().find(|q| q.dlq).unwrap();
        letter.id = format!("{}-dlq", letter.id);
    }
    renew(&w, &id, "holder");
    let (letter, d) = w.step().unwrap();
    assert!(letter.dlq);
    assert_eq!(d, Disposition::Ack);
    assert!(!w.logs.contains("🪦 Gave up"));
    // Its retry finds the request busy and sends the next waiting copy.
    renew(&w, &id, "holder");
    let (retry, d) = w.step().unwrap();
    assert!(retry.body.contains("\"lease\":\"retry-"), "{}", retry.body);
    assert_eq!(d, Disposition::Ack);
    let next = w
        .queues
        .pending
        .borrow()
        .iter()
        .filter(|q| q.body.contains("\"lease\":\"copy-"))
        .count();
    assert_eq!(next, 1);
    // The holder dies: the waiting copy finishes the request.
    w.drain();
    assert_eq!(w.state(&id), "closed");
    assert_eq!(w.discord.posts("1").len(), 2);
    let summary = w.last_patch().expect("a summary")["embeds"][0].clone();
    assert_eq!(summary["fields"][0]["value"], "2");
}

/// Delivers what is due up to `until` while `holder` lives: its step renews the lease every
/// minute (`renew_at`), and once more at `until`.
fn run_holder_until(w: &World, id: &str, holder: &str, until: u64, renew_at: &mut u64) {
    loop {
        let due = w.queues.pending.borrow().iter().map(|q| q.due_ms).min();
        if due.is_some_and(|d| d <= *renew_at && d <= until) {
            w.step().unwrap();
        } else if *renew_at <= until {
            w.clock.set((*renew_at).max(w.clock.now()));
            renew(w, id, holder);
            *renew_at += 60_000;
        } else {
            w.clock.set(until.max(w.clock.now()));
            renew(w, id, holder);
            return;
        }
    }
}

/// When the next queued message is due.
fn next_due(w: &World) -> u64 {
    w.queues
        .pending
        .borrow()
        .iter()
        .map(|q| q.due_ms)
        .min()
        .expect("a queued message")
}

#[test]
fn an_unmatched_holder_letter_gives_up_a_copy_whose_sender_letter_was_dropped() {
    // F6 step 1 + F10: the holder, a finalize sent without a lease, dispatches under its
    // message id past its 13-minute timer. A duplicate finalize sends the waiting copy; that
    // copy, back while the holder lives, is told five times to send the next one, every send
    // fails before it goes out, and its dead letter's three DLQ deliveries fail before the
    // Store applies them (Queues drops it): the record names a copy that was never sent. Then
    // the holder dies, and its dead letter comes with a new id. Spared under the holder's own
    // live lease, it got no retry while the record covered one, and the request stayed
    // dispatching with nothing queued until the 48 h GC (the round-2.6 regression verifier's
    // probe; one dropped dead letter). A letter without a lease while the lease is a message id
    // may be that holder's own: it gives the record up and keeps its retry, which takes the
    // request over once the lease expired.
    let w = World::new();
    let id = held_request(&w, "holder");
    let t0 = w.clock.now();
    let mut renew_at = t0 + 60_000;
    run_holder_until(&w, &id, "holder", t0 + 14 * 60_000, &mut renew_at);
    assert!(w.queues.pending.borrow().is_empty());
    w.queues.pending.borrow_mut().push_back(Queued {
        queue: QueueName::Dispatch,
        body: Message::finalize(&id).outgoing(0).body,
        due_ms: w.clock.now(),
        id: "dup-0".into(),
        attempts: 0,
        dlq: false,
    });
    let (q, d) = w.step().unwrap();
    assert_eq!((q.id.as_str(), d), ("dup-0", Disposition::Ack));
    let sender = last_sent_lease(&w);
    let carries = format!("\"lease\":\"{sender}\"");
    // The copy's sends fail before they go out: it dies after five deliveries, each of which
    // recorded a new waiting copy.
    w.queues.fail_next.set(1_000);
    while !w.queues.pending.borrow().iter().any(|q| q.dlq) {
        run_holder_until(&w, &id, "holder", next_due(&w) - 1, &mut renew_at);
        let (q, d) = w.step().unwrap();
        assert!(q.body.contains(&carries), "{}", q.body);
        assert!(matches!(d, Disposition::Retry { .. }), "{d:?}");
    }
    // Its dead letter's three DLQ deliveries fail before the Store applies them: dropped.
    for _ in 0..3 {
        w.store.fail.borrow_mut().push("dlq".into());
    }
    while !w.queues.pending.borrow().is_empty() {
        run_holder_until(&w, &id, "holder", next_due(&w) - 1, &mut renew_at);
        let (q, _) = w.step().unwrap();
        assert!(q.dlq && q.body.contains(&carries), "{}", q.body);
    }
    w.queues.fail_next.set(0);
    let record = w.store.query(&format!(
        "SELECT copy_lease, copy_prev FROM requests WHERE id = '{id}'"
    ));
    assert_eq!(record[0][1].as_str(), Some(sender.as_str()));
    assert!(record[0][0].as_str().is_some_and(|c| c != sender));
    // The holder dies 10 s later; its dead letter comes with a new id.
    let dies = w.clock.now() + 10_000;
    run_holder_until(&w, &id, "holder", dies, &mut renew_at);
    w.queues.pending.borrow_mut().push_back(Queued {
        queue: QueueName::Dispatch,
        body: Message::finalize(&id).outgoing(0).body,
        due_ms: dies,
        id: "holder-dlq".into(),
        attempts: 0,
        dlq: true,
    });
    let (letter, d) = w.step().unwrap();
    assert!(letter.dlq);
    assert_eq!(d, Disposition::Ack);
    assert!(
        !w.queues.pending.borrow().is_empty(),
        "the holder's letter left nothing queued"
    );
    // Its retry waits for the dead holder's lease, then posts both jobs; the interaction token
    // has expired by then, so the summary is only logged.
    w.drain();
    assert_eq!(w.state(&id), "closed");
    assert_eq!(w.discord.posts("1").len(), 2);
    assert!(w.logs.contains(&format!(
        "🧾 Summary for interaction {id} not delivered: posted=2 issues=0"
    )));
}

/// The request of a holder sent without a lease (`holder`, its message id) that dispatched past
/// its 13-minute timer (which found the lease live), with the waiting copy a duplicate finalize
/// sent: returns the request id, the holder's next renewal and the copy's lease.
fn a_holder_past_its_timer_with_a_waiting_copy(w: &World) -> (String, u64, String) {
    let id = held_request(w, "holder");
    let t0 = w.clock.now();
    let mut renew_at = t0 + 60_000;
    run_holder_until(w, &id, "holder", t0 + 14 * 60_000, &mut renew_at);
    assert!(w.queues.pending.borrow().is_empty());
    assert!(w
        .queues
        .sent_messages()
        .iter()
        .any(|m| matches!(m, Message::Timer { .. })));
    w.queues.pending.borrow_mut().push_back(Queued {
        queue: QueueName::Dispatch,
        body: Message::finalize(&id).outgoing(0).body,
        due_ms: w.clock.now(),
        id: "dup-0".into(),
        attempts: 0,
        dlq: false,
    });
    let (q, d) = w.step().unwrap();
    assert_eq!((q.id.as_str(), d), ("dup-0", Disposition::Ack));
    let copy = last_sent_lease(w);
    assert!(copy.starts_with("copy-"), "{copy}");
    (id, renew_at, copy)
}

/// The holder dies a second from now (it renews its lease no more), and its dead letter comes
/// with a new id.
fn the_holder_dies_unmatched(w: &World, id: &str, renew_at: &mut u64) {
    let dies = w.clock.now() + 1_000;
    run_holder_until(w, id, "holder", dies, renew_at);
    w.queues.pending.borrow_mut().push_back(Queued {
        queue: QueueName::Dispatch,
        body: Message::finalize(id).outgoing(0).body,
        due_ms: dies,
        id: "holder-dlq".into(),
        attempts: 0,
        dlq: true,
    });
}

/// The request's waiting copy and the finalize that sent it.
fn waiting_copy(w: &World, id: &str) -> (Option<String>, Option<String>) {
    let row = w.store.query(&format!(
        "SELECT copy_lease, copy_prev FROM requests WHERE id = '{id}'"
    ));
    (
        row[0][0].as_str().map(str::to_string),
        row[0][1].as_str().map(str::to_string),
    )
}

/// Delivers what is queued until the finalize carrying `lease` is dead-lettered, then drops its
/// dead letter: its three DLQ deliveries fail before the Store applies them.
fn drop_the_dead_letter_of(w: &World, lease: &str) {
    let carries = format!("\"lease\":\"{lease}\"");
    let letter_queued = |w: &World| {
        w.queues
            .pending
            .borrow()
            .iter()
            .any(|q| q.dlq && q.body.contains(&carries))
    };
    while !letter_queued(w) {
        let (q, _) = w.step().expect("the finalize carrying the lease");
        assert!(q.body.contains(&carries), "{}", q.body);
    }
    for _ in 0..3 {
        w.store.fail.borrow_mut().push("dlq".into());
    }
    while letter_queued(w) {
        let (q, d) = w.step().unwrap();
        assert!(q.dlq && q.body.contains(&carries), "{}", q.body);
        assert!(matches!(d, Disposition::Retry { .. }), "{d:?}");
    }
}

#[test]
fn a_copy_recorded_after_an_unmatched_holder_letter_covers_the_retry_its_send_lost() {
    // The residual the runbook states (Known residuals: behind the lease of a holder that died
    // unmatched, one dropped dead letter is enough), pinned so that the statement stays exact.
    // The holder, a finalize sent without a lease, dispatches past its 13-minute timer; the
    // waiting copy a duplicate finalize sent cannot send the next one (its sends fail before they
    // go out), so each of its deliveries records a new waiting copy that is never sent. The holder
    // dies between the copy's second and third deliveries, its dead letter under a new id: at its
    // first delivery the letter gives the record up and gets a retry, whose send fails too. The
    // copy's third delivery records a new waiting copy, which covers that retry: the letter,
    // delivered again, gets none. The copy then dies and its dead letter is dropped: one dropped
    // dead letter, nothing queued, and the request waits for the 48 h GC (the round-2.7 chaos
    // verifier's probe V1).
    let w = World::new();
    let (id, mut renew_at, copy) = a_holder_past_its_timer_with_a_waiting_copy(&w);
    let carries = format!("\"lease\":\"{copy}\"");
    w.queues.fail_next.set(1_000);
    for _ in 0..2 {
        run_holder_until(&w, &id, "holder", next_due(&w) - 1, &mut renew_at);
        let (q, d) = w.step().unwrap();
        assert!(q.body.contains(&carries), "{}", q.body);
        assert!(matches!(d, Disposition::Retry { .. }), "{d:?}");
    }
    assert_eq!(waiting_copy(&w, &id).1.as_deref(), Some(copy.as_str()));
    the_holder_dies_unmatched(&w, &id, &mut renew_at);
    // The holder's letter gives the record up and keeps its retry; the retry's send fails.
    let (letter, d) = w.step().unwrap();
    assert_eq!(letter.id, "holder-dlq");
    assert!(matches!(d, Disposition::Retry { .. }), "{d:?}");
    assert_eq!(waiting_copy(&w, &id).0, None);
    // The copy, delivered again, records a new waiting copy, whose send fails.
    let (q, d) = w.step().unwrap();
    assert!(q.body.contains(&carries), "{}", q.body);
    assert!(matches!(d, Disposition::Retry { .. }), "{d:?}");
    let (next, sender) = waiting_copy(&w, &id);
    assert!(next.is_some_and(|c| c != copy));
    assert_eq!(sender.as_deref(), Some(copy.as_str()));
    // The letter, delivered again: that copy covers its retry, so it gets none.
    let (letter, d) = w.step().unwrap();
    assert_eq!((letter.id.as_str(), d), ("holder-dlq", Disposition::Ack));
    assert!(!w.logs.contains("🪦 Gave up"));
    // The copy dies with its dead letter dropped: one dropped dead letter.
    drop_the_dead_letter_of(&w, &copy);
    w.queues.fail_next.set(0);
    assert!(w.queues.pending.borrow().is_empty());
    assert!(!w
        .queues
        .sent_messages()
        .iter()
        .any(|m| matches!(m, Message::Finalize { lease: Some(l), .. } if l.starts_with("retry-"))));
    assert_eq!(w.state(&id), "dispatching");
    assert!(w.discord.posts("1").is_empty());
}

#[test]
fn a_copy_recorded_after_an_unmatched_holder_letter_covers_its_late_retry() {
    // The same residual when that retry goes out: Queues delivers it after the copy, delivered
    // again, recorded a new waiting copy and sent it, so the retry ends at its `/plan` without a
    // copy of its own. That copy is then lost (its five deliveries and its dead letter's three
    // all fail before the Store applies them): one dropped dead letter, nothing queued, past the
    // 13-minute timer.
    let w = World::new();
    let (id, mut renew_at, copy) = a_holder_past_its_timer_with_a_waiting_copy(&w);
    let carries = format!("\"lease\":\"{copy}\"");
    // The copy's first two deliveries cannot send the next copy.
    w.queues.fail_next.set(2);
    for _ in 0..2 {
        run_holder_until(&w, &id, "holder", next_due(&w) - 1, &mut renew_at);
        let (q, d) = w.step().unwrap();
        assert!(q.body.contains(&carries), "{}", q.body);
        assert!(matches!(d, Disposition::Retry { .. }), "{d:?}");
    }
    the_holder_dies_unmatched(&w, &id, &mut renew_at);
    // The holder's letter gives the record up and gets a retry, which Queues delivers 20 s late.
    let (letter, d) = w.step().unwrap();
    assert_eq!((letter.id.as_str(), d), ("holder-dlq", Disposition::Ack));
    assert_eq!(waiting_copy(&w, &id).0, None);
    let retry = last_sent_lease(&w);
    assert!(retry.starts_with("retry-"), "{retry}");
    let carries_retry = format!("\"lease\":\"{retry}\"");
    hold(&w, &carries_retry, w.clock.now() + 20_000);
    // The copy, delivered again first, records a new waiting copy and sends it.
    let (q, d) = w.step().unwrap();
    assert!(q.body.contains(&carries), "{}", q.body);
    assert_eq!(d, Disposition::Ack);
    let waiting = last_sent_lease(&w);
    assert_eq!(
        waiting_copy(&w, &id),
        (Some(waiting.clone()), Some(copy.clone()))
    );
    // The retry finds the request busy (the dead holder's lease is live) and that copy due: it
    // ends without a copy of its own.
    let (q, d) = w.step().unwrap();
    assert!(q.body.contains(&carries_retry), "{}", q.body);
    assert_eq!(d, Disposition::Ack);
    assert_eq!(last_sent_lease(&w), waiting);
    // The waiting copy is lost: its deliveries fail before its `/plan` applies, and its dead
    // letter is dropped.
    for _ in 0..5 {
        w.store
            .fail_body
            .borrow_mut()
            .push(format!("\"lease_id\":\"{waiting}\""));
    }
    drop_the_dead_letter_of(&w, &waiting);
    assert!(w.queues.pending.borrow().is_empty());
    assert_eq!(w.state(&id), "dispatching");
    assert!(w.discord.posts("1").is_empty());
}

#[test]
fn dead_busy_copies_with_new_ids_leave_a_live_dispatch_alone() {
    // F10 + F6: while a long dispatch holds the lease (Discord asks for 70 s after every post),
    // the copies busy finalizes send of themselves die one after the other, and their dead
    // letters come with new message ids. A lease-less copy's letter could not be told from the
    // holder's: three were spared, the fourth took the request's retry and the fifth closed
    // the request under the dispatcher (its last commits refused, no summary). Each copy now
    // carries a lease of its own, so its letter is never the holder's: none is counted, and the
    // dispatcher finishes.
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
    for n in 0..5 {
        // A second finalize finds the request busy and sends a copy of itself.
        w.queues.pending.borrow_mut().push_back(Queued {
            queue: QueueName::Dispatch,
            body: Message::finalize(&id).outgoing(0).body,
            due_ms: 0,
            id: format!("extra-{n}"),
            attempts: 0,
            dlq: false,
        });
        let (q, d) = w.step().unwrap();
        assert_eq!(
            (q.id.as_str(), d),
            (format!("extra-{n}").as_str(), Disposition::Ack)
        );
        // That copy dies: its dead letter comes with a new id.
        let copy = {
            let mut pending = w.queues.pending.borrow_mut();
            let i = pending
                .iter()
                .rposition(|p| p.body.contains("\"t\":\"finalize\"") && !p.dlq)
                .expect("the copy");
            pending.remove(i).unwrap()
        };
        w.queues.pending.borrow_mut().push_back(Queued {
            id: format!("{}-dlq", copy.id),
            attempts: 0,
            dlq: true,
            due_ms: 0,
            ..copy
        });
        let (letter, d) = w.step().unwrap();
        assert!(letter.dlq);
        assert_eq!(d, Disposition::Ack);
        assert_eq!(w.state(&id), "dispatching", "{:?}", w.logs.lines());
    }
    w.drain();
    assert_eq!(
        w.logs
            .count(&format!("🪦 Dead-lettered finalize for request {id}")),
        5
    );
    assert!(!w.logs.contains("🪦 Gave up"));
    assert_eq!(w.state(&id), "closed");
    assert_eq!(w.posted_keys().len(), 10);
    let summary = w.last_patch().expect("a summary")["embeds"][0].clone();
    assert_eq!(summary["fields"][0]["value"], "10");
}

/// 40 jobs from one poster, with `MAX_JOBS_PER_SOURCE` 80 (the first chunk posts 28).
fn forty_jobs() -> World {
    let w = World::with_config(test_config(&[("MAX_JOBS_PER_SOURCE", "80")]));
    let jobs: Vec<Value> = (0..40)
        .map(|i| {
            job(
                &format!("Job {i}"),
                "art",
                &format!("https://jobs.example.com/{i}"),
            )
        })
        .collect();
    w.openai.push(openai_jobs(Value::Array(jobs)));
    w
}

/// Runs the first finalize, then delivers it again (`lag_ms` later) while its continuation
/// runs, both at once with Store calls taking 5 ms.
fn sender_beside_its_continuation(lag_ms: u64) {
    let w = forty_jobs();
    let (id, _) = w.post(&format!("image: {POSTER}"));
    let first = loop {
        let (q, _) = w.step().expect("a message");
        if q.body.contains("\"t\":\"finalize\"") {
            break q;
        }
    };
    let continuation = {
        let mut pending = w.queues.pending.borrow_mut();
        let i = pending
            .iter()
            .position(|q| q.body.contains("\"t\":\"finalize\""))
            .expect("a continuation");
        pending.remove(i).unwrap()
    };
    assert_eq!(w.discord.all_posts().len(), 28);
    w.store.latency_ms.set(5);
    let ctx = w.ctx();
    let first_meta = MessageMeta {
        id: first.id.clone(),
        attempts: 2,
    };
    let continuation_meta = MessageMeta {
        id: continuation.id.clone(),
        attempts: 1,
    };
    let redelivered = async {
        w.clock.sleep(lag_ms).await;
        flow::consume(&ctx, ConsumerQueue::Dispatch, &first.body, &first_meta).await
    };
    let continued = flow::consume(
        &ctx,
        ConsumerQueue::Dispatch,
        &continuation.body,
        &continuation_meta,
    );
    run(&w.clock, join(redelivered, continued));
    w.store.latency_ms.set(0);
    w.drain();
    let nonces: Vec<String> = w
        .discord
        .all_posts()
        .iter()
        .map(|p| p["nonce"].as_str().unwrap().to_string())
        .collect();
    let unique: BTreeSet<&String> = nonces.iter().collect();
    assert_eq!((nonces.len(), unique.len()), (40, 40), "lag {lag_ms} ms");
    for patch in w.discord.patches() {
        let summary = &patch["embeds"][0];
        assert_eq!(summary["fields"][0]["value"], "40", "lag {lag_ms} ms");
        assert_eq!(
            summary["description"].as_str().unwrap().lines().count(),
            40,
            "lag {lag_ms} ms"
        );
    }
    assert_eq!(w.discord.patches().len(), 1, "lag {lag_ms} ms");
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn a_redelivered_sender_does_not_dispatch_beside_its_continuation() {
    // F6 continuations: the first finalize posts 28 jobs, hands the request over to a
    // continuation and acks. The ack is lost, so Queues delivers that finalize again while the
    // continuation runs. Only one of them may dispatch: every job is posted once, and one
    // summary lists the 40 jobs. In step, both would post every job (Discord dedupes the
    // nonce only for a few minutes); one step behind, the late one would skip what the other
    // committed and send a summary without those jobs. When the sender plans first (lag 0), it
    // takes its lease back and the continuation waits behind it.
    sender_beside_its_continuation(0);
    sender_beside_its_continuation(2);
    sender_beside_its_continuation(7);
}

#[test]
fn a_continuation_that_could_not_be_sent_gives_the_lease_back() {
    // The continuation's send fails: the sender's redelivery takes the lease back at its
    // `/plan` and resumes 15 s later, instead of waiting for the continuation's lease to expire
    // (180 s).
    let w = forty_jobs();
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"t\":\"parse\""))
    {
        w.step();
    }
    w.queues.fail_next.set(1);
    let (_, d) = w.step().expect("the finalize");
    assert!(matches!(d, Disposition::Retry { delay_s: 15 }));
    let sent_at = w.clock.now();
    w.drain();
    assert_eq!(w.discord.all_posts().len(), 40);
    assert_eq!(w.state(&id), "closed");
    assert!(!w.logs.contains("is being finalized elsewhere"));
    let closed = w
        .store
        .int(&format!("SELECT closed_ms FROM requests WHERE id = '{id}'"));
    assert!(
        closed - (sent_at as i64) < 60_000,
        "closed {} ms later",
        closed - sent_at as i64
    );
}

/// Takes the first queued message whose body contains `needle`.
fn take(w: &World, needle: &str) -> Queued {
    let mut pending = w.queues.pending.borrow_mut();
    let i = pending
        .iter()
        .position(|q| q.body.contains(needle))
        .expect("a message");
    pending.remove(i).unwrap()
}

/// The first finalize of a 40-job post hands over, and the continuation's send reports an
/// error although the message went out. The continuation runs at once, beside the sender; a
/// take-back step from the sender (if it sends one) lands `take_back_ms` later than it would.
/// The sender is then delivered again. Returns the posts' nonces and the summary PATCHes.
fn continuation_sent_despite_an_error(take_back_ms: u64) -> (Vec<String>, Vec<Value>, String) {
    let w = forty_jobs();
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"t\":\"parse\""))
    {
        w.step();
    }
    let first = take(&w, "\"t\":\"finalize\"");
    w.clock.set(first.due_ms);
    w.store.latency_ms.set(5);
    w.queues.fail_after_next.set(1);
    w.store
        .slow_body
        .borrow_mut()
        .push(("\"lease_to\"".into(), take_back_ms));
    let ctx = w.ctx();
    let first_meta = MessageMeta {
        id: first.id.clone(),
        attempts: 1,
    };
    let sender = flow::consume(&ctx, ConsumerQueue::Dispatch, &first.body, &first_meta);
    let continuation = async {
        loop {
            let found = {
                let mut pending = w.queues.pending.borrow_mut();
                pending
                    .iter()
                    .position(|q| q.body.contains("\"lease\""))
                    .map(|i| pending.remove(i).unwrap())
            };
            if let Some(c) = found {
                let meta = MessageMeta {
                    id: c.id.clone(),
                    attempts: 1,
                };
                return flow::consume(&ctx, ConsumerQueue::Dispatch, &c.body, &meta).await;
            }
            w.clock.sleep(1).await;
        }
    };
    let (sent, _) = run(&w.clock, join(sender, continuation));
    if let Disposition::Retry { delay_s } = sent {
        let mut again = first.clone();
        again.attempts = 1;
        again.due_ms = w.clock.now() + u64::from(delay_s) * 1000;
        w.queues.pending.borrow_mut().push_back(again);
    }
    w.store.latency_ms.set(0);
    w.drain();
    let nonces = w
        .discord
        .all_posts()
        .iter()
        .map(|p| p["nonce"].as_str().unwrap().to_string())
        .collect();
    (nonces, w.discord.patches(), w.state(&id))
}

#[test]
fn a_continuation_that_started_keeps_its_lease() {
    // F6: the continuation's send reported an error after the message went out. Whenever the
    // sender's take-back lands (before the continuation planned, while it posts, or after its
    // final flush), one dispatcher posts each job once and one summary is sent.
    for take_back_ms in [0, 2, 6, 12, 20, 40, 400] {
        let (nonces, patches, state) = continuation_sent_despite_an_error(take_back_ms);
        let unique: BTreeSet<&String> = nonces.iter().collect();
        assert_eq!(
            (nonces.len(), unique.len()),
            (40, 40),
            "take-back {take_back_ms} ms later"
        );
        assert_eq!(patches.len(), 1, "take-back {take_back_ms} ms later");
        assert_eq!(patches[0]["embeds"][0]["fields"][0]["value"], "40");
        assert_eq!(state, "closed");
    }
}

/// Runs the source phase of a 40-job post; returns the request id.
fn forty_jobs_collected(w: &World) -> String {
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"t\":\"parse\""))
    {
        w.step();
    }
    id
}

/// After a first finalize that stopped at `stopped_at`: every job posted once, one summary,
/// and the request closed within a minute (not after the minted lease's 180 s).
fn resumed_at_once(w: &World, id: &str, stopped_at: u64) {
    w.drain();
    let nonces: BTreeSet<String> = w
        .discord
        .all_posts()
        .iter()
        .map(|p| p["nonce"].as_str().unwrap().to_string())
        .collect();
    assert_eq!((w.discord.all_posts().len(), nonces.len()), (40, 40));
    assert_eq!(w.discord.patches().len(), 1);
    assert_eq!(w.state(id), "closed");
    assert!(!w.logs.contains("is being finalized elsewhere"));
    let closed = w
        .store
        .int(&format!("SELECT closed_ms FROM requests WHERE id = '{id}'"));
    assert!(
        closed - (stopped_at as i64) < 60_000,
        "closed {} ms later",
        closed - stopped_at as i64
    );
}

#[test]
fn a_lost_handover_answer_does_not_hold_the_request_back() {
    // F6: the step that hands the request over applied, but its answer was lost, so no
    // continuation was sent and nobody carries the minted lease. The sender's redelivery takes
    // the lease back at once instead of waiting for it to expire.
    let w = forty_jobs();
    let id = forty_jobs_collected(&w);
    w.store
        .lose_answer_of
        .borrow_mut()
        .push("\"handover\":true".into());
    let (_, d) = w.step().expect("the finalize");
    assert!(matches!(d, Disposition::Retry { delay_s: 15 }));
    assert_eq!(w.discord.all_posts().len(), 28);
    resumed_at_once(&w, &id, w.clock.now());
}

#[test]
fn a_sender_killed_before_sending_its_continuation_resumes_at_once() {
    // F6: the invocation dies after the handover step, while the continuation's send is in
    // flight (nothing was enqueued). Queues delivers the sender again; it takes its lease back.
    let w = forty_jobs();
    let id = forty_jobs_collected(&w);
    let first = take(&w, "\"t\":\"finalize\"");
    w.clock.set(first.due_ms);
    w.queues.send_delay_ms.set(1_000);
    let ctx = w.ctx();
    let meta = MessageMeta {
        id: first.id.clone(),
        attempts: 1,
    };
    let invocation = Box::pin(flow::consume(
        &ctx,
        ConsumerQueue::Dispatch,
        &first.body,
        &meta,
    ));
    let kill = Box::pin(w.clock.sleep(500));
    let killed = matches!(
        run(&w.clock, futures_util::future::select(invocation, kill)),
        futures_util::future::Either::Right(_)
    );
    assert!(killed);
    assert_eq!(w.discord.all_posts().len(), 28);
    assert!(!w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"lease\"")));
    w.queues.send_delay_ms.set(0);
    let killed_at = w.clock.now();
    let mut again = first.clone();
    again.attempts = 1;
    again.due_ms = killed_at + 15_000;
    w.queues.pending.borrow_mut().push_back(again);
    resumed_at_once(&w, &id, killed_at);
}

#[test]
fn a_dead_finalize_hands_its_lease_to_the_retry_at_once() {
    // F10: every delivery of a finalize planned (taking the lease under its message id), then
    // failed. The dead letter keeps the message id (as the local Queues simulator does), so the
    // DLQ releases that lease and the retried finalize posts at once, instead of waiting for
    // the lease to expire (180 s).
    let w = World::new();
    w.openai.push(openai_jobs(json!([job(
        "Artist",
        "art",
        "https://jobs.example.com/1"
    )])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    for _ in 0..5 {
        w.store.fail_after.borrow_mut().push("plan".into());
    }
    let mut dead_at = None;
    while let Some((q, _)) = w.step() {
        if q.dlq && dead_at.is_none() {
            dead_at = Some(w.clock.now());
        }
    }
    let dead_at = dead_at.expect("a dead letter");
    assert!(w.logs.contains(&format!(
        "🪦 Dead-lettered finalize for request {id} after 5 deliveries"
    )));
    assert!(!w.logs.contains("is being finalized elsewhere"));
    assert_eq!(w.state(&id), "closed");
    let closed = w
        .store
        .int(&format!("SELECT closed_ms FROM requests WHERE id = '{id}'"));
    assert!(
        closed - (dead_at as i64) < 10_000,
        "closed {} ms after the dead letter",
        closed - dead_at as i64
    );
    // The crashed chunks made job 0 a poison job; the summary still went out at once.
    assert_eq!(w.discord.patches().len(), 1);
}

#[test]
fn a_dead_continuation_that_handed_over_leaves_the_rest_to_its_continuation() {
    // F10 + F6: the original finalize dies before planning (its dead letter gets the request's
    // counted retry, which posts the first 28 jobs and hands over). The continuation's first
    // four deliveries fail at `/plan`; its fifth posts 3 jobs, meets a long 429, hands over to
    // a continuation due in 30 s, and the send reports an error although it went out: the
    // continuation is dead-lettered while the next one is queued. Counting that dead letter
    // gave the request up under the queued continuation (9 jobs never posted, no summary). It
    // now gets one more try, not counted, and the request ends with its 40 jobs and a summary.
    let w = forty_jobs();
    let id = forty_jobs_collected(&w);
    let mut posts: Vec<_> = (0..31)
        .map(|_| discord_json(200, json!({"id": "1", "channel_id": "1"})))
        .collect();
    posts.push(discord_json(
        429,
        json!({"message": "You are being rate limited.", "retry_after": 30.0, "global": false}),
    ));
    w.discord
        .script(HttpMethod::Post, "/channels/1/messages", posts);
    // The original finalize: five deliveries failing at `/plan`.
    for _ in 0..5 {
        w.store.fail.borrow_mut().push("plan".into());
    }
    while !w.logs.contains("🪦 Dead-lettered finalize") {
        w.step().expect("a message");
    }
    // The retry: 28 jobs, then the handover to cont-1.
    let continuation = loop {
        w.step().expect("a message");
        let found = w
            .queues
            .pending
            .borrow()
            .iter()
            .find(|q| q.body.contains("\"lease\":\"cont-"))
            .cloned();
        if let Some(q) = found {
            break q;
        }
    };
    assert_eq!(w.discord.all_posts().len(), 28);
    // cont-1: four deliveries fail at `/plan`; the fifth posts 3 jobs and hands over.
    for _ in 0..4 {
        w.store.fail.borrow_mut().push("plan".into());
    }
    for attempt in 1..=5 {
        if attempt == 5 {
            w.queues.fail_after_next.set(1);
        }
        let (q, d) = loop {
            let (q, d) = w.step().expect("a message");
            if q.id == continuation.id {
                break (q, d);
            }
        };
        assert_eq!(q.attempts, attempt);
        assert!(matches!(d, Disposition::Retry { .. }));
    }
    // 28 + 3 posted, and the 429'd attempt.
    assert_eq!(w.discord.all_posts().len(), 32);
    assert!(w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"lease\":\"cont-2\"")));
    w.drain();
    assert!(!w.logs.contains("🪦 Gave up"), "{:?}", w.logs.lines());
    assert_eq!(w.logs.count("🪦 Dead-lettered finalize"), 2);
    assert_eq!(w.state(&id), "closed");
    let nonces: BTreeSet<String> = w
        .discord
        .all_posts()
        .iter()
        .map(|p| p["nonce"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(nonces.len(), 40);
    assert_eq!(w.posted_keys().len(), 40);
    assert_eq!(w.discord.patches().len(), 1);
    assert_eq!(
        w.last_patch().unwrap()["embeds"][0]["fields"][0]["value"],
        "40"
    );
}

/// The next message `step` delivers is a finalize (not a dead letter).
fn finalize_is_next(w: &World) -> bool {
    w.queues
        .pending
        .borrow()
        .iter()
        .enumerate()
        .min_by_key(|(i, q)| (q.due_ms, *i))
        .is_some_and(|(_, q)| !q.dlq && q.body.contains("\"t\":\"finalize\""))
}

#[test]
fn dead_holders_with_new_ids_end_with_a_retry_or_a_logged_give_up() {
    // F10: every finalize delivery dies right after its `/plan` applied, until four finalize
    // messages were dead-lettered, and the dead letters reach the DLQ with new message ids.
    // The first holder carried no lease, so its letter cannot be matched: it gets one more
    // try, not counted, and so does each retry that dies while that lease lives (it waits
    // behind it). The retry that takes the lease over carries a lease of its own, so its letter
    // is matched and counted, and the request's retry ends it with its summary. Answering a
    // dead holder's letter with nothing used to leave the request dispatching with no message
    // to finish it once its 13-minute timer had run.
    let w = World::new();
    w.openai.push(openai_jobs(json!([
        job("Artist", "art", "https://jobs.example.com/1"),
        job("Coder", "dev", "https://jobs.example.com/2")
    ])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"t\":\"parse\""))
    {
        w.step();
    }
    // The first delivery dies holding the lease; the 13-minute timer then runs while the
    // lease lives and does nothing.
    w.store.fail_after.borrow_mut().push("plan".into());
    w.step();
    deliver_matching(&w, &["\"t\":\"timer\""]);
    assert_eq!(w.state(&id), "dispatching");
    let mut n = 0;
    loop {
        let dying = w.logs.count("🪦 Dead-lettered finalize") < 4;
        if dying && finalize_is_next(&w) {
            w.store.fail_after.borrow_mut().push("plan".into());
        }
        if w.step().is_none() {
            break;
        }
        n += 1;
        assert!(n < 2_000, "message loop");
        for q in w.queues.pending.borrow_mut().iter_mut() {
            if q.dlq && !q.id.ends_with("-dlq") {
                q.id = format!("{}-dlq", q.id);
            }
        }
    }
    assert_eq!(w.logs.count("🪦 Dead-lettered finalize"), 4);
    assert_eq!(w.state(&id), "closed", "{:?}", w.logs.lines());
    assert!(!w.logs.contains("🪦 Gave up"));
    assert_eq!(w.discord.patches().len(), 1);
    let summary = w.last_patch().unwrap()["embeds"][0].clone();
    assert_eq!(summary["title"], "📬 Job posting summary");
}

/// A one-job post whose every finalize delivery fails after `/plan` (so its finalize is
/// dead-lettered); returns the request id.
fn dead_finalize(w: &World) -> String {
    w.openai.push(openai_jobs(json!([job(
        "Artist",
        "art",
        "https://jobs.example.com/1"
    )])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    for _ in 0..5 {
        w.store.fail_after.borrow_mut().push("plan".into());
    }
    id
}

#[test]
fn a_lost_dead_letter_answer_keeps_the_promised_retry() {
    // F10: the `/v1/dlq` answer to a dead finalize ("one more try") is lost, so the DLQ
    // delivers the dead letter again. It used to count twice and close the request without a
    // summary; the same letter now gets the same answer, and the retry finishes the request.
    let w = World::new();
    let id = dead_finalize(&w);
    w.store
        .lose_answer_of
        .borrow_mut()
        .push("\"t\":\"finalize\"".into());
    w.drain();
    assert!(w.logs.contains(&format!(
        "🪦 Dead-lettered finalize for request {id} after 5 deliveries"
    )));
    assert!(w.logs.contains("⚠️ Transient error in dead letter"));
    assert!(!w.logs.contains("🪦 Gave up"));
    assert_eq!(w.state(&id), "closed");
    assert_eq!(w.discord.patches().len(), 1);
    assert_eq!(
        w.last_patch().unwrap()["embeds"][0]["title"],
        "📬 Job posting summary"
    );
}

#[test]
fn a_lost_give_up_answer_still_logs_the_give_up() {
    // F10: the dead letter that closes the request loses its answer; the DLQ delivers it again
    // and the give-up is answered again, so `🪦 Gave up` is still logged.
    let w = World::new();
    let id = dead_finalize(&w);
    // The retry dies too: five more failed deliveries.
    for _ in 0..5 {
        w.store.fail_after.borrow_mut().push("plan".into());
    }
    let mut armed = false;
    while let Some((q, _)) = w.step() {
        if q.dlq && !armed {
            // The first dead letter got its retry; the next `/v1/dlq` answer, the give-up of
            // the retry's dead letter, is lost.
            armed = true;
            w.store
                .lose_answer_of
                .borrow_mut()
                .push("\"t\":\"finalize\"".into());
        }
    }
    assert!(w.store.lose_answer_of.borrow().is_empty());
    assert!(w.logs.contains("⚠️ Transient error in dead letter"));
    // Two dead letters; the second was delivered twice.
    assert_eq!(w.logs.count("🪦 Dead-lettered finalize"), 3);
    assert!(w.logs.contains(&format!("🪦 Gave up on request {id}")));
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn a_dispatch_whose_deliveries_keep_dying_after_progress_reaches_its_summary() {
    // F10: each delivery of a 12-job dispatch commits one job, posts the next and dies before
    // that commit (its Store call fails before it applies). Each message's five deliveries end
    // in the DLQ, which gives the request one more try per dead finalize and closes it at the
    // next one. It used to close the request at the second dead letter, 10 jobs in, without a
    // summary, although every delivery had moved the dispatch on. Only dead letters without
    // progress in between count now: the retries finish the 12 jobs and the summary lists them.
    let w = World::with_config(test_config(&[("MAX_JOBS_PER_SOURCE", "80")]));
    let jobs: Vec<Value> = (0..12)
        .map(|i| {
            job(
                &format!("Job {i}"),
                "art",
                &format!("https://jobs.example.com/{i}"),
            )
        })
        .collect();
    w.openai.push(openai_jobs(Value::Array(jobs)));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    for seq in 1..12 {
        w.store
            .fail_body
            .borrow_mut()
            .push(format!("\"done\":{{\"seq\":{seq},"));
    }
    w.drain();
    assert!(w.store.fail_body.borrow().is_empty());
    assert_eq!(w.logs.count("🪦 Dead-lettered finalize"), 2);
    assert!(!w.logs.contains("🪦 Gave up"));
    assert_eq!(w.state(&id), "closed");
    let summary = w.last_patch().expect("a summary")["embeds"][0].clone();
    assert_eq!(summary["title"], "📬 Job posting summary");
    assert_eq!(summary["fields"][0]["value"], "12");
    assert_eq!(w.posted_keys().len(), 12);
}

/// A post of two posters: `first.png` gives one job, `second.png` another.
fn two_posters(w: &World) -> String {
    w.openai.on(
        "first.png",
        vec![openai_jobs(json!([job(
            "Early",
            "art",
            "https://jobs.example.com/early"
        )]))],
    );
    w.openai.on(
        "second.png",
        vec![openai_jobs(json!([job(
            "Late",
            "dev",
            "https://jobs.example.com/late"
        )]))],
    );
    w.post("image: https://cdn.example.com/first.png image: https://cdn.example.com/second.png")
        .0
}

/// Moves the queued message whose body contains `needle` to `due_ms`.
fn hold(w: &World, needle: &str, due_ms: u64) {
    for q in w.queues.pending.borrow_mut().iter_mut() {
        if q.body.contains(needle) {
            q.due_ms = due_ms;
        }
    }
}

#[test]
fn a_crashed_interim_does_not_hold_back_the_summary() {
    // F9: the summary timer took the interim lease, then its invocation died before
    // `/interim_done`. The last source ends 10 s later. Queues delivers the timer again (same
    // message id, same holder): it finds the request ready and gives the lease up, so the
    // summary goes out at once instead of after the lease (330 s, past the 15-minute token).
    let w = World::new();
    let id = two_posters(&w);
    let at = START_MS + 13 * 60_000;
    hold(&w, "second.png", at + 10_000);
    w.drain_until(at - 1);
    let timer = {
        let mut pending = w.queues.pending.borrow_mut();
        let i = pending
            .iter()
            .position(|q| q.body.contains("\"t\":\"timer\""))
            .expect("the summary timer");
        pending.remove(i).unwrap()
    };
    w.clock.set(timer.due_ms);
    let ctx = w.ctx();
    let answer = run(
        &w.clock,
        StoreClient::new(&ctx.store).timer(&TimerRequest {
            rid: id.clone(),
            stage: TimerStage::Summary,
            holder: format!("timer:{}", timer.id),
            jobs_max: 100,
        }),
    )
    .unwrap();
    assert!(matches!(answer, TimerResponse::Interim { .. }));
    let mut again = timer.clone();
    again.due_ms = timer.due_ms + 15_000;
    again.attempts = 1;
    w.queues.pending.borrow_mut().push_back(again);
    w.drain();
    let summary = w.last_patch().expect("a summary")["embeds"][0].clone();
    assert_eq!(summary["title"], "📬 Job posting summary");
    assert_eq!(summary["fields"][0]["value"], "2");
    assert!(!w.logs.contains("not delivered"));
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn a_dead_summary_timer_still_brings_the_hard_stop() {
    // F10: the second source's message is lost, and the summary timer is dead-lettered (the
    // Store failed its five deliveries). The DLQ runs the summary stage without the interim
    // message: it schedules the hard stop, which ends collection at T0 + 2 h and posts what was
    // found.
    let w = World::new();
    let id = two_posters(&w);
    w.queues
        .pending
        .borrow_mut()
        .retain(|q| !q.body.contains("second.png"));
    w.drain_until(START_MS + 12 * 60_000);
    for _ in 0..5 {
        w.store.fail.borrow_mut().push("timer".into());
    }
    w.drain();
    assert!(w.logs.contains(&format!(
        "🪦 Dead-lettered timer for request {id} after 5 deliveries"
    )));
    assert!(w.logs.contains(&format!(
        "⏰ Request {id}: 1 source(s) did not finish by the hard deadline"
    )));
    assert!(!w.logs.contains("still collecting at 13 min"));
    assert_eq!(w.discord.all_posts().len(), 1);
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn a_dead_hard_timer_still_stops_collection() {
    // F10: the summary stage ran (interim message, hard stop scheduled), then the hard-stage
    // timer is dead-lettered. The DLQ abandons the unfinished source and finalizes.
    let w = World::new();
    let id = two_posters(&w);
    w.queues
        .pending
        .borrow_mut()
        .retain(|q| !q.body.contains("second.png"));
    w.drain_until(START_MS + 60 * 60_000);
    assert!(w.logs.contains(&format!(
        "⏰ Request {id} still collecting at 13 min: 1/2 source(s) done"
    )));
    for _ in 0..5 {
        w.store.fail.borrow_mut().push("timer".into());
    }
    w.drain();
    assert!(w.logs.contains(&format!(
        "🪦 Dead-lettered timer for request {id} after 5 deliveries"
    )));
    assert!(w.logs.contains(&format!(
        "⏰ Request {id}: 1 source(s) did not finish by the hard deadline"
    )));
    assert_eq!(w.discord.all_posts().len(), 1);
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn a_dead_interim_gives_its_lease_up_in_the_dlq() {
    // F10: every delivery of the summary timer took the interim lease, then lost the Store's
    // answer, so the timer was dead-lettered holding the lease (330 s). The dead letter keeps
    // its message id, so the DLQ releases that lease: the last source, ending at 14:05, gets
    // its summary at once, within the 15-minute token.
    let w = World::new();
    let id = two_posters(&w);
    hold(&w, "second.png", START_MS + 14 * 60_000 + 5_000);
    w.drain_until(START_MS + 12 * 60_000);
    for _ in 0..5 {
        w.store.fail_after.borrow_mut().push("timer".into());
    }
    w.drain();
    assert!(w.logs.contains(&format!(
        "🪦 Dead-lettered timer for request {id} after 5 deliveries"
    )));
    let summary = w.last_patch().expect("a summary")["embeds"][0].clone();
    assert_eq!(summary["title"], "📬 Job posting summary");
    assert_eq!(summary["fields"][0]["value"], "2");
    assert!(!w.logs.contains("not delivered"));
    assert_eq!(w.state(&id), "closed");
}
