//! F1-F3: interaction receipt, `/jobbot status` and the admission of `post`/`preview`
//! (CLI-06..09, CLI-32, design F1-F3, Q1, 8.4.3, 8.4.16).

mod common;

use common::world::*;
use futures_util::future::join;
use la_commu_core::flow::{self, admission, ConsumerQueue, MessageMeta};
use la_commu_core::io::{HttpMethod, Level, Timer};
use la_commu_core::queue_msg::Message;
use la_commu_core::snowflake::DISCORD_EPOCH_MS;
use serde_json::{json, Value};

fn content(reply: &Value) -> &str {
    reply["data"]["content"].as_str().unwrap_or("")
}

fn card(reply: &Value) -> &Value {
    &reply["data"]["embeds"][0]
}

#[test]
fn ping_stale_unknown_and_misconfigured() {
    let w = World::new();
    let ping = json!({"id": w.snowflake(), "application_id": APP, "type": 1});
    let r = w.send(&ping);
    assert_eq!(
        (r.reply.status, r.reply.body.as_str()),
        (200, r#"{"type":1}"#)
    );
    // A replayed body older than 15 minutes is refused (m2).
    let mut old = w.interaction("status", None, "42", "0");
    let stale_id = (((START_MS - 16 * 60_000) - DISCORD_EPOCH_MS) << 22).to_string();
    old["id"] = json!(stale_id);
    assert_eq!(w.send(&old).reply.status, 401);
    assert_eq!(
        w.logs.at(Level::Debug),
        ["🔐 Rejected interaction: created 960 s ago"]
    );
    // Unknown subcommand or command name: STR-N7.
    let unknown = w.interaction("resync", None, "42", "0");
    assert_eq!(
        content(&World::reply_json(&w.send(&unknown))),
        "Unknown command."
    );
    let mut other = w.interaction("status", None, "42", "0");
    other["data"]["name"] = json!("other");
    assert_eq!(
        content(&World::reply_json(&w.send(&other))),
        "Unknown command."
    );
    // Invalid JSON.
    let ctx = w.ctx();
    let bad = run(
        &w.clock,
        admission::handle_interaction(&ctx, b"{nope", w.clock.now()),
    );
    assert_eq!(bad.reply.status, 400);
    // Misconfigured: PING still answers, commands get STR-N6.
    let reply =
        admission::handle_without_config(ping.to_string().as_bytes(), w.clock.now(), &w.logs);
    assert_eq!(reply.body, r#"{"type":1}"#);
    let cmd = w.interaction("post", Some("https://a.com"), "42", "0");
    let reply =
        admission::handle_without_config(cmd.to_string().as_bytes(), w.clock.now(), &w.logs);
    // A stale body without a configuration is refused the same way.
    let stale =
        admission::handle_without_config(old.to_string().as_bytes(), w.clock.now(), &w.logs);
    assert_eq!(stale.status, 401);
    let v: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(v["type"], 4);
    assert_eq!(
        content(&v),
        "⚠️ The bot is misconfigured; check the Worker logs."
    );
    assert_eq!(v["data"]["flags"], 64);
}

#[test]
fn guild_only_everywhere() {
    // GUILD-1 (STR-01) before any accounting.
    let w = World::new();
    for sub in ["status", "post", "preview"] {
        let mut i = w.interaction(sub, Some("https://a.com/x"), "42", "0");
        i.as_object_mut().unwrap().remove("guild_id");
        let v = World::reply_json(&w.send(&i));
        assert_eq!(
            content(&v),
            "Run this command inside a Discord server.",
            "{sub}"
        );
        assert_eq!(v["data"]["flags"], 64);
        assert_eq!(v["data"]["allowed_mentions"], json!({"parse": []}));
    }
    assert_eq!(w.store.count("admit"), 0);
}

#[test]
fn members_are_rate_limited() {
    // CLI-06: post and preview share one budget; the notice is ephemeral and timed; no rows.
    let w = World::with_config(test_config(&[
        ("JOBBOT_MAX_REQUESTS_PER_HOUR", "2"),
        ("JOBBOT_MAX_REQUESTS_PER_DAY", "10"),
    ]));
    let (_, r1) = w.post("image: https://cdn.example.com/a.png");
    let (_, r2) = w.preview("image: https://cdn.example.com/b.png");
    assert_eq!(
        (r1["type"].as_u64(), r2["type"].as_u64()),
        (Some(5), Some(5))
    );
    let (id3, r3) = w.post("image: https://cdn.example.com/c.png");
    assert_eq!(r3["type"], 4);
    assert_eq!(r3["data"]["flags"], 64);
    let text = content(&r3);
    assert!(text.contains("2 /jobbot requests per hour"), "{text}");
    assert!(text.contains("<t:"));
    assert_eq!(w.state(&id3), "");
    assert!(w
        .logs
        .contains("⏳ Rate limited user42 (2/hour), retry in 3600s"));
    w.drain_for(10_000);
    assert_eq!(w.openai.requests.borrow().len(), 2);
    // An hour later a preview works again.
    w.clock.advance(3_600_000);
    let (_, r4) = w.preview("image: https://cdn.example.com/d.png");
    assert_eq!(r4["type"], 5);
    w.drain_for(10_000);
    assert_eq!(w.openai.requests.borrow().len(), 3);
}

#[test]
fn trusted_members_bypass() {
    // CLI-07: Manage Server, Administrator and a listed user id.
    let w = World::with_config(test_config(&[
        ("JOBBOT_MAX_REQUESTS_PER_HOUR", "1"),
        ("JOBBOT_MAX_REQUESTS_PER_DAY", "1"),
        ("JOBBOT_TRUSTED_USER_IDS", "555"),
    ]));
    for (user, perms) in [("42", "32"), ("43", "8"), ("555", "0")] {
        for _ in 0..2 {
            let i = w.interaction(
                "preview",
                Some("image: https://cdn.example.com/p.png"),
                user,
                perms,
            );
            assert_eq!(World::reply_json(&w.send(&i))["type"], 5, "{user}");
        }
    }
    assert_eq!(w.store.int("SELECT COUNT(*) FROM rate_stamps"), 0);
}

#[test]
fn status_is_not_rate_limited() {
    // CLI-08 and F2: config order, ✅/⚠️ lines, the persisted-routes footer (Q12, 8.4.14).
    let w = World::with_config(test_config(&[
        ("JOBBOT_MAX_REQUESTS_PER_HOUR", "1"),
        ("JOBBOT_MAX_REQUESTS_PER_DAY", "1"),
    ]));
    for _ in 0..3 {
        let v = World::reply_json(&w.send(&w.interaction("status", None, "42", "0")));
        assert_eq!(v["type"], 4);
        let e = card(&v);
        assert_eq!(e["title"], "📊 la-commu-discord-bot status");
        // Python dict order: the four default teams first (art, game_design, dev, others).
        assert_eq!(
            e["description"],
            "✅ `art` → <#1>\n⚠️ `game_design` → id:3\n✅ `dev` → <#2>\n⚠️ `others` → id:4"
        );
        assert_eq!(e["color"], 5793266);
        assert_eq!(e["footer"]["text"], "Cached routes: 0");
    }
    // One attempt with a 1.5 s timeout.
    let calls = w.discord.calls(HttpMethod::Get, "/guilds/123/channels");
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].timeout_ms, 1500);
    assert!(calls[0].bot_auth);
    // A verified route is counted; when Discord fails, the cache answers.
    w.openai.push(openai_jobs(
        json!([{"job_title": "Animator", "company_name": "S", "team": "art"}]),
    ));
    w.post("image: https://cdn.example.com/p.png");
    w.drain_for(60_000);
    w.discord.script(
        HttpMethod::Get,
        "/guilds/123/channels",
        vec![discord_text(502, "bad gateway")],
    );
    let v = World::reply_json(&w.send(&w.interaction("status", None, "42", "0")));
    let e = card(&v);
    assert_eq!(e["footer"]["text"], "Cached routes: 1");
    assert_eq!(
        e["description"],
        "✅ `art` → <#1>\n⚠️ `game_design` → id:3\n⚠️ `dev` → id:2\n⚠️ `others` → id:4"
    );
}

#[test]
fn cap_note_in_error_card() {
    // CLI-09: the first 20 (or 50 for Manage Server) URLs in order, STR-04 first in the card.
    for (perms, n) in [("2048", 20usize), ("32", 50)] {
        let w = World::new();
        let urls: Vec<String> = (0..60)
            .map(|i| format!("https://site{i:02}.example/job"))
            .collect();
        let payload = w.interaction("preview", Some(&urls.join(" ")), "42", perms);
        assert_eq!(World::reply_json(&w.send(&payload))["type"], 5);
        w.drain_for(60 * 60_000);
        let mut fetched = w.pages.urls();
        fetched.sort();
        assert_eq!(fetched, urls[..n].to_vec());
        let patch = w.last_patch().unwrap();
        let details = patch["embeds"][0]["fields"][0]["value"].as_str().unwrap();
        assert!(details.starts_with(&format!(
            "Only the first {n} URLs were processed; {} extra URL(s) were ignored.",
            60 - n
        )));
        assert_eq!(patch["embeds"][0]["title"], "⚠️ Preview failed");
    }
}

#[test]
fn blank_reference_gets_the_no_url_card() {
    // Q1 fixed and 8.4.16: an immediate type 4 card, the slot stays used.
    let w = World::with_config(test_config(&[("JOBBOT_MAX_REQUESTS_PER_HOUR", "1")]));
    let (_, v) = w.post("   \n  ");
    assert_eq!(v["type"], 4);
    let e = card(&v);
    assert_eq!(e["title"], "⚠️ Post failed");
    assert_eq!(e["description"], "No job listings were detected.");
    assert_eq!(
        e["fields"][0]["value"],
        "No URLs detected in reference text."
    );
    assert!(w.logs.contains("🎯 jobbot post by user42 (interaction "));
    assert!(w
        .logs
        .contains("📝 Job parsing produced no results: No URLs detected in reference text."));
    let (_, v) = w.preview("no links here");
    assert!(content(&v).contains("1 /jobbot requests per hour"));
}

#[test]
fn aborted_admission_releases_slot() {
    // CLI-32 and P11: the 2.3 s race and a queue failure both give the slot back.
    let w = World::with_config(test_config(&[("JOBBOT_MAX_REQUESTS_PER_HOUR", "1")]));
    w.store.latency_ms.set(3_000);
    let payload = w.interaction(
        "preview",
        Some("image: https://cdn.example.com/p.png"),
        "42",
        "2048",
    );
    let id = payload["id"].as_str().unwrap().to_string();
    let v = World::reply_json(&w.send(&payload));
    assert_eq!(v["type"], 4);
    assert_eq!(card(&v)["description"], "The request could not be started.");
    assert_eq!(
        card(&v)["fields"][0]["value"],
        "Cloudflare did not accept the request; try again in a minute."
    );
    assert!(w
        .logs
        .contains("⚠️ Interaction expired before defer in jobbot_preview"));
    assert_eq!(w.state(&id), "");
    assert_eq!(w.store.int("SELECT COUNT(*) FROM rate_stamps"), 0);
    // Its queued source stops at source_start (gone); no OpenAI call.
    w.store.latency_ms.set(0);
    w.drain();
    assert!(w.openai.requests.borrow().is_empty());
    // A queue failure: the admission is aborted too.
    w.queues.fail_next.set(1);
    let (id, v) = w.post("image: https://cdn.example.com/q.png");
    assert_eq!(card(&v)["description"], "The request could not be started.");
    assert_eq!(w.state(&id), "");
    assert!(w
        .logs
        .contains("🚫 Could not queue the sources of interaction"));
    assert_eq!(w.store.int("SELECT COUNT(*) FROM rate_stamps"), 0);
    // The next preview is allowed and parses the poster; the following post is blocked.
    let (_, v) = w.preview("image: https://cdn.example.com/p.png");
    assert_eq!(v["type"], 5);
    w.drain_for(60_000);
    assert_eq!(w.openai.requests.borrow().len(), 1);
    let (_, v) = w.post("image: https://cdn.example.com/x.png");
    assert!(content(&v).contains("1 /jobbot requests per hour"));
}

#[test]
fn store_unreachable_gives_the_not_started_card() {
    let w = World::new();
    w.store.down.set(true);
    let (_, v) = w.post("https://a.com/x");
    assert_eq!(card(&v)["description"], "The request could not be started.");
    assert!(!w.logs.at(Level::Error).is_empty());
}

#[test]
fn guild_allowlist() {
    // STR-N9; status is not restricted.
    let w = World::with_config(test_config(&[("JOBBOT_GUILD_IDS", "999")]));
    let (_, v) = w.post("https://a.com/x");
    assert_eq!(content(&v), "This bot is not enabled in this server.");
    assert_eq!(w.store.count("admit"), 0);
    let v = World::reply_json(&w.send(&w.interaction("status", None, "42", "0")));
    assert_eq!(card(&v)["title"], "📊 la-commu-discord-bot status");
    let w = World::with_config(test_config(&[("JOBBOT_GUILD_IDS", "999, 123")]));
    assert_eq!(w.post("image: https://c.com/p.png").1["type"], 5);
}

#[test]
fn blocked_memo_skips_the_store() {
    // m4: a blocked user is answered from the isolate memo.
    let w = World::with_config(test_config(&[("JOBBOT_MAX_REQUESTS_PER_HOUR", "1")]));
    w.post("image: https://c.com/1.png");
    let (_, blocked) = w.post("image: https://c.com/2.png");
    let admits = w.store.count("admit");
    w.clock.advance(5_000);
    let (_, memo) = w.post("image: https://c.com/3.png");
    assert_eq!(w.store.count("admit"), admits);
    assert_eq!(content(&memo), content(&blocked));
    assert_eq!(w.logs.count("⏳ Rate limited user42 (1/hour)"), 2);
}

#[test]
fn daily_capacity() {
    // STR-N8 and the WARNING; nothing stored.
    let w = World::with_config(test_config(&[("DAILY_SOURCES_MAX", "1")]));
    let (id, v) = w.post("https://a.com/1 https://b.com/2");
    assert_eq!(
        content(&v),
        "⏳ The job bot has reached its daily capacity. You can try again <t:1795564800:R> (<t:1795564800:t>)."
    );
    assert!(w.logs.contains("📊 Daily capacity reached (sources)"));
    assert_eq!(w.state(&id), "");
}

#[test]
fn admitted_post_queues_timer_first_then_sources() {
    // F3: the summary timer goes first (m9), then the claimed sources (≤ lanes), then type 5.
    let w = World::new();
    let (id, v) = w.post("see https://a.com/1 and https://b.com/2 image: https://c.com/p.png");
    assert_eq!(v, json!({"type": 5, "data": {"flags": 64}}));
    let sent = w.queues.sent_with_delay();
    assert!(matches!(&sent[0], (Message::Timer { .. }, 780)));
    assert_eq!(sent.len(), 3);
    assert!(matches!(&sent[1].0, Message::Fetch { idx: 0, .. }));
    assert!(matches!(&sent[2].0, Message::Fetch { idx: 1, .. }));
    assert!(w.logs.contains(&format!("🎯 jobbot post by user42 (interaction {id}): see https://a.com/1 and https://b.com/2 image: https://c.com/p.png")));
    // The sources started now: the two lanes (the image waits for a free lane).
    assert!(w
        .logs
        .contains(&format!("📥 Queued 2 source(s) for interaction {id}")));
    // The same interaction again (a replay) is answered with type 5 and changes nothing.
    assert_eq!(w.state(&id), "collecting");
}

#[test]
fn a_lost_admit_answer_is_undone() {
    // F3: the Store stored the admission but its answer was lost. The user gets the "not
    // started" card, so the admission is undone (with the stamp recorded with the request): the
    // slot and the budget are free, and nothing runs.
    let w = World::with_config(test_config(&[("JOBBOT_MAX_REQUESTS_PER_HOUR", "1")]));
    w.store.fail_after.borrow_mut().push("admit".into());
    let (id, v) = w.post("image: https://cdn.example.com/p.png");
    assert_eq!(card(&v)["description"], "The request could not be started.");
    assert!(w
        .logs
        .contains(&format!("🚫 Could not admit interaction {id}: ")));
    assert_eq!(w.state(&id), "");
    assert_eq!(w.store.int("SELECT COUNT(*) FROM rate_stamps"), 0);
    assert_eq!(
        w.store.int("SELECT COALESCE(SUM(sources), 0) FROM budget"),
        0
    );
    assert!(w.queues.sent_messages().is_empty());
    let (_, v) = w.post("image: https://cdn.example.com/q.png");
    assert_eq!(v["type"], 5);
}

#[test]
fn undoing_an_admission_is_retried() {
    // F3: the timer was queued, the sources' send failed, and the first attempt to undo the
    // admission failed too. The next attempt undoes it, so the timer finds no request at 13
    // minutes and the "not started" card is never edited.
    let w = World::with_config(test_config(&[("JOBBOT_MAX_REQUESTS_PER_HOUR", "1")]));
    w.queues.pass_first.set(1);
    w.queues.fail_next.set(1);
    w.store.fail.borrow_mut().push("abort_admission".into());
    let (id, v) = w.post("image: https://cdn.example.com/p.png");
    assert_eq!(card(&v)["description"], "The request could not be started.");
    assert!(w.logs.contains(&format!(
        "🚫 Could not queue the sources of interaction {id}: injected queue failure"
    )));
    assert_eq!(w.store.count("abort_admission"), 2);
    assert_eq!(w.state(&id), "");
    assert_eq!(w.store.int("SELECT COUNT(*) FROM rate_stamps"), 0);
    w.drain();
    assert!(w.discord.patches().is_empty());
    assert!(w.openai.requests.borrow().is_empty());
    assert!(!w.logs.contains("Could not release"));
    // When every attempt fails, the failure is logged.
    let w = World::new();
    w.queues.fail_next.set(1);
    for _ in 0..5 {
        w.store.fail.borrow_mut().push("abort_admission".into());
    }
    let (id, _) = w.post("image: https://cdn.example.com/p.png");
    assert_eq!(w.store.count("abort_admission"), 5);
    assert_eq!(
        w.clock.slept().iter().filter(|ms| **ms >= 500).sum::<u64>(),
        7_500
    );
    assert!(w.logs.contains(&format!(
        "🚫 Could not release the admission of interaction {id}: injected failure on abort_admission"
    )));
}

#[test]
fn a_late_admission_is_undone_even_when_the_first_attempt_fails() {
    // P11: the 2.3 s timer won; the admission lands later and is undone, here on the second
    // attempt.
    let w = World::with_config(test_config(&[("JOBBOT_MAX_REQUESTS_PER_HOUR", "1")]));
    w.store.latency_ms.set(3_000);
    w.store.fail.borrow_mut().push("abort_admission".into());
    let payload = w.interaction(
        "post",
        Some("image: https://cdn.example.com/p.png"),
        "42",
        "2048",
    );
    let id = payload["id"].as_str().unwrap().to_string();
    let v = World::reply_json(&w.send(&payload));
    assert_eq!(card(&v)["description"], "The request could not be started.");
    assert_eq!(w.store.count("abort_admission"), 2);
    assert_eq!(w.state(&id), "");
    assert_eq!(w.store.int("SELECT COUNT(*) FROM rate_stamps"), 0);
    w.store.latency_ms.set(0);
    w.drain();
    assert!(w.discord.patches().is_empty());
}

#[test]
fn a_late_undo_drops_a_request_that_dispatched_nothing() {
    // F3 (P11): the 2.3 s deadline won, so the user saw "The request could not be started";
    // the admission landed later and the undo came even later. Meanwhile the poster was parsed
    // and collection ended (`ready`), its finalize still queued. The request is undone like a
    // collecting one: its finalize and timer find nothing, so no job is posted and the card is
    // never edited, and the slot is free again.
    let w = World::with_config(test_config(&[("JOBBOT_MAX_REQUESTS_PER_HOUR", "1")]));
    w.openai.push(openai_jobs(json!([{
        "job_title": "Artist", "company_name": "Pixel Forge", "team": "art",
        "job_url": "https://jobs.example.com/artist"
    }])));
    // The admission lands after the deadline, the undo 20 s after it.
    w.store
        .slow_body
        .borrow_mut()
        .push(("\"sources_max\"".into(), 3_000));
    w.store
        .slow_body
        .borrow_mut()
        .push(("\"stamp_id\"".into(), 20_000));
    let payload = w.interaction(
        "post",
        Some("image: https://cdn.example.com/p.png"),
        "42",
        "2048",
    );
    let id = payload["id"].as_str().unwrap().to_string();
    let ctx = w.ctx();
    let raw = payload.to_string();
    let mut reply = run(
        &w.clock,
        admission::handle_interaction(&ctx, raw.as_bytes(), w.clock.now()),
    );
    let v = World::reply_json(&reply);
    assert_eq!(card(&v)["description"], "The request could not be started.");
    let undo = reply.continuation.take().expect("the undo");
    let collect = async {
        loop {
            let parse = {
                let mut pending = w.queues.pending.borrow_mut();
                pending
                    .iter()
                    .position(|q| q.body.contains("\"t\":\"parse\""))
                    .map(|i| pending.remove(i).unwrap())
            };
            if let Some(q) = parse {
                let meta = MessageMeta {
                    id: q.id.clone(),
                    attempts: 1,
                };
                flow::consume(&ctx, ConsumerQueue::Sources, &q.body, &meta).await;
                return;
            }
            w.clock.sleep(100).await;
        }
    };
    run(&w.clock, join(undo, collect));
    assert_eq!(w.state(&id), "");
    assert!(w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"t\":\"finalize\"")));
    w.drain();
    assert!(w.discord.all_posts().is_empty());
    assert!(w.discord.patches().is_empty());
    assert!(!w.logs.contains("before it could be undone"));
    assert_eq!(w.store.int("SELECT COUNT(*) FROM rate_stamps"), 0);
    assert_eq!(
        w.store.int("SELECT COALESCE(SUM(sources), 0) FROM budget"),
        0
    );
    let (_, v) = w.post("image: https://cdn.example.com/q.png");
    assert_eq!(v["type"], 5);
}

#[test]
fn a_retried_undo_leaves_the_next_user_s_stamp_alone() {
    // F3: the sources' send failed, so the admission is undone. The first attempt applies but
    // its answer is lost; while the undo pauses, another member is admitted and SQLite gives
    // their stamp the id just freed. The retried undo must not delete it.
    let w = World::with_config(test_config(&[("JOBBOT_MAX_REQUESTS_PER_HOUR", "1")]));
    w.queues.pass_first.set(1);
    w.queues.fail_next.set(1);
    w.store
        .fail_after
        .borrow_mut()
        .push("abort_admission".into());
    let payload = w.interaction(
        "post",
        Some("image: https://cdn.example.com/p.png"),
        "42",
        "2048",
    );
    let ctx = w.ctx();
    let raw = payload.to_string();
    let mut reply = run(
        &w.clock,
        admission::handle_interaction(&ctx, raw.as_bytes(), w.clock.now()),
    );
    let v = World::reply_json(&reply);
    assert_eq!(card(&v)["description"], "The request could not be started.");
    let first_stamp = w.store.int("SELECT MAX(id) FROM rate_stamps");
    let undo = reply.continuation.take().expect("the undo");
    let other = async {
        w.clock.sleep(100).await;
        let payload = w.interaction(
            "post",
            Some("image: https://cdn.example.com/q.png"),
            "43",
            "2048",
        );
        let raw = payload.to_string();
        let reply = admission::handle_interaction(&ctx, raw.as_bytes(), w.clock.now()).await;
        assert_eq!(World::reply_json(&reply)["type"], 5);
    };
    run(&w.clock, join(undo, other));
    assert_eq!(w.store.count("abort_admission"), 2);
    assert_eq!(
        w.store
            .int("SELECT COUNT(*) FROM rate_stamps WHERE user_id = '43'"),
        1
    );
    assert_eq!(
        w.store
            .int("SELECT id FROM rate_stamps WHERE user_id = '43'"),
        first_stamp,
        "the second stamp reused the id"
    );
    assert_eq!(
        w.store
            .int("SELECT COUNT(*) FROM rate_stamps WHERE user_id = '42'"),
        0
    );
}
