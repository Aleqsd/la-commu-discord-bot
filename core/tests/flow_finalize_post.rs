//! F6 end to end through the queue simulator: dispatch, dedupe, channel routing, summary,
//! continuations, poison jobs, give-up, breakers, the interim message and the hard stop
//! (CLI-01..03, 11, 24, 27..29, P1, D7, M3, 4.2).

mod common;

use common::world::*;
use la_commu_core::flow::finalize_post::MAX_STALLS;
use la_commu_core::flow::{self, ConsumerQueue, Disposition, MessageMeta};
use la_commu_core::history::lookup_keys;
use la_commu_core::io::{HttpMethod, Level, QueueName, Sql, TransportError};
use la_commu_core::jobs::JobPosting;
use la_commu_core::queue_msg::Message;
use la_commu_core::store_api::{
    DoneKind, PlanRequest, PlanResponse, StepDone, StepRequest, StepReserve, StepResponse,
    StoreClient,
};
use serde_json::{json, Value};

const POSTER: &str = "https://cdn.example.com/p.png";
const CAREERS: &str = "https://studio.example.com/careers";

fn job(title: &str, team: &str) -> Value {
    json!({"job_title": title, "company_name": "Pixel Forge", "team": team})
}

fn summary(w: &World) -> Value {
    let patch = w.last_patch().expect("a PATCH");
    patch["embeds"][0].clone()
}

fn notes(embed: &Value) -> String {
    embed["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "Notes" || f["name"] == "Details")
        .map(|f| f["value"].as_str().unwrap().to_string())
        .unwrap_or_default()
}

/// Posts a poster whose model answer is `jobs`, and runs everything.
fn post_poster(w: &World, poster: &str, jobs: Value) -> String {
    w.openai.push(openai_jobs(jobs));
    let (id, reply) = w.post(&format!("image: {poster}"));
    assert_eq!(reply["type"], 5);
    w.drain();
    id
}

#[test]
fn posts_to_mapped_channel() {
    // CLI-01, CLI-24: one art job → channel 1, summary, request closed.
    let w = World::new();
    let id = post_poster(
        &w,
        POSTER,
        json!([{"job_title": "Environment Artist", "company_name": "Pixel Forge", "team": "art", "job_url": "https://jobs.example.com/env"}]),
    );
    let posts = w.discord.posts("1");
    assert_eq!(posts.len(), 1);
    let embed = &posts[0]["embeds"][0];
    assert!(embed["title"]
        .as_str()
        .unwrap()
        .contains("Environment Artist"));
    assert_eq!(posts[0]["allowed_mentions"], json!({"parse": []}));
    assert_eq!(posts[0]["enforce_nonce"], true);
    let s = summary(&w);
    assert_eq!(s["title"], "📬 Job posting summary");
    assert_eq!(
        s["description"],
        "• Environment Artist @ Pixel Forge → <#1>"
    );
    assert_eq!(s["color"], 3066993);
    assert_eq!(
        s["fields"],
        json!([{"name": "Jobs Posted", "value": "1", "inline": true}])
    );
    assert_eq!(w.state(&id), "closed");
    assert!(w
        .logs
        .contains("📤 Posted 'Environment Artist' to #art-jobs in guild 123"));
    assert!(w
        .logs
        .contains("📌 Cached channel #art-jobs for team art in guild 123"));
    assert!(w.logs.contains(&format!(
        "📚 jobbot post result interaction {id}: posted=1 issues=0"
    )));
    assert_eq!(w.posted_keys(), ["https://jobs.example.com/env"]);
    // The PATCH waited for T0 + 3 s and used the webhook route without the bot token.
    let patch = &w
        .discord
        .calls(HttpMethod::Patch, "/webhooks/77/itok/messages/@original")[0];
    assert!(!patch.bot_auth);
    assert!(w.clock.slept().contains(&3_000) || w.clock.slept().iter().any(|s| *s > 0));
}

#[test]
fn missing_channel_is_reported() {
    // CLI-02: the configured channel is not in the guild → nothing posted, one STR-13 issue.
    let w = World::with_config(test_config(&[(
        "JOB_TEAM_CHANNEL_IDS",
        "art:99,dev:2,game_design:3,others:4",
    )]));
    post_poster(&w, POSTER, json!([job("Environment Artist", "art")]));
    assert!(w.discord.all_posts().is_empty());
    let s = summary(&w);
    assert_eq!(
        s["description"],
        "No jobs were posted because of routing errors."
    );
    assert_eq!(s["color"], 15105570);
    assert_eq!(
        notes(&s),
        format!("No destination channel mapped for team `art` (origin: {POSTER}).")
    );
    assert!(w
        .logs
        .contains("⚠️ Channel id 99 for team art not found in guild 123"));
    assert!(w
        .logs
        .contains("🏷️ Missing channel for team art in guild 123"));
    // The reservation was released (abort).
    assert_eq!(w.store.int("SELECT COUNT(*) FROM history"), 0);
}

#[test]
fn duplicates_are_skipped() {
    // CLI-03 and Q5: the second post of the same job is a duplicate; one embed in total.
    let w = World::new();
    let jobs = json!([{"job_title": "Environment Artist", "company_name": "Voxel", "team": "art", "job_url": "https://jobs.example.com/env"}]);
    post_poster(&w, POSTER, jobs.clone());
    post_poster(&w, "https://cdn.example.com/other.png", jobs);
    assert_eq!(w.discord.posts("1").len(), 1);
    let s = summary(&w);
    assert_eq!(
        s["description"],
        "No jobs were posted because of routing errors."
    );
    assert!(notes(&s)
        .contains("Skipped duplicate `Environment Artist` (https://jobs.example.com/env)."));
    assert!(w.logs.contains("🔁 Duplicate job ignored: 'Environment Artist' origin=https://jobs.example.com/env guild=123"));
}

#[test]
fn three_poster_jobs_posted_once() {
    // CLI-11: three jobs from one poster are posted in order; a second run skips all three.
    let w = World::new();
    let jobs = json!([
        job("Concept Artist", "art"),
        job("Gameplay Programmer", "dev"),
        job("Level Designer", "art")
    ]);
    post_poster(&w, POSTER, jobs.clone());
    let titles: Vec<String> = w
        .discord
        .all_posts()
        .iter()
        .map(|p| p["embeds"][0]["title"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        titles,
        [
            "🎨 Concept Artist",
            "💻 Gameplay Programmer",
            "🎨 Level Designer"
        ]
    );
    assert_eq!(notes(&summary(&w)), "");
    post_poster(&w, POSTER, jobs);
    assert_eq!(w.discord.all_posts().len(), 3);
    let n = notes(&summary(&w));
    assert_eq!(n.matches("Skipped duplicate").count(), 3);
    assert_eq!(
        n.lines().next().unwrap(),
        format!("Skipped duplicate `Concept Artist` ({POSTER}).")
    );
}

#[test]
fn two_identical_jobs_in_one_request() {
    // 2.5: job s is committed in the call that reserves s + 1 → one post and one STR-12.
    let w = World::new();
    let j = json!({"job_title": "Env", "company_name": "V", "team": "art", "job_url": "https://jobs.example.com/x"});
    post_poster(&w, POSTER, json!([j.clone(), j]));
    assert_eq!(w.discord.all_posts().len(), 1);
    // The first one shares its URL with the second, so both are keyed by URL + company + title.
    assert!(notes(&summary(&w)).contains("Skipped duplicate `Env`"));
}

#[test]
fn failed_first_post_lets_an_identical_second_job_post() {
    // TEST-CLI-03/11 order: a failed first post releases its reservation.
    let w = World::new();
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_json(
            400,
            json!({"message": "Invalid Form Body", "code": 50035}),
        )],
    );
    let j = json!({"job_title": "Env", "company_name": "V", "team": "art", "job_url": "https://jobs.example.com/x"});
    post_poster(&w, POSTER, json!([j.clone(), j]));
    assert_eq!(
        w.discord
            .calls(HttpMethod::Post, "/channels/1/messages")
            .len(),
        2
    );
    let s = summary(&w);
    assert_eq!(s["fields"][0]["value"], "1");
    assert!(notes(&s).contains(
        "Failed to post `Env` to #art-jobs: 400 Bad Request (error code: 50035): Invalid Form Body"
    ));
    assert!(w.logs.contains("🚫 Failed to post 'Env' to #art-jobs in guild 123: 400 Bad Request (error code: 50035): Invalid Form Body"));
}

#[test]
fn reworded_single_job_is_duplicate() {
    // CLI-27: a single job without its own URL is keyed by the page; a reworded repost with a
    // tracking parameter is caught.
    let w = World::new();
    w.serve_html(CAREERS, "<main><h1>Producer</h1></main>");
    w.openai.push(openai_jobs(
        json!([{"job_title": "Producer", "company_name": "Studio", "team": "others"}]),
    ));
    w.discord.add_channel("4", GUILD, "others");
    w.post(CAREERS);
    w.drain();
    assert_eq!(w.posted_keys(), [CAREERS]);
    let tracked = format!("{CAREERS}?utm_source=discord");
    w.serve_html(&tracked, "<main><h1>Producer</h1></main>");
    w.openai.push(openai_jobs(json!([{"job_title": "Senior Producer (reworded)", "company_name": "Studio Inc", "team": "others"}])));
    w.post(&tracked);
    w.drain();
    assert_eq!(w.discord.all_posts().len(), 1);
    assert!(notes(&summary(&w)).contains("Skipped duplicate"));
}

#[test]
fn model_cannot_mark_shared() {
    // CLI-28: the model's `shared_link: true` is recomputed to false; the key is the URL alone.
    let w = World::new();
    post_poster(
        &w,
        POSTER,
        json!([{"job_title": "A", "company_name": "B", "team": "art", "job_url": "https://jobs.example.com/a", "shared_link": true}]),
    );
    assert_eq!(w.posted_keys(), ["https://jobs.example.com/a"]);
}

#[test]
fn old_careers_line_does_not_block() {
    // CLI-29: a legacy careers-page line does not block the shared jobs listed on it.
    let w = World::new();
    let ctx = w.ctx();
    run(
        &w.clock,
        StoreClient::new(&ctx.store).history_import(format!("{CAREERS}\n")),
    )
    .unwrap();
    w.serve_html(CAREERS, "<p>Two jobs</p>");
    w.openai.push(openai_jobs(json!([
        job("Animator", "art"),
        job("Rigger", "art")
    ])));
    w.post(CAREERS);
    w.drain();
    assert_eq!(w.discord.posts("1").len(), 2);
}

#[test]
fn extra_and_unknown_teams_route_to_others() {
    // Q4 and Q3: unknown teams go to `others`; the embed keeps the raw team.
    let w = World::new();
    w.discord.add_channel("4", GUILD, "others");
    post_poster(
        &w,
        POSTER,
        json!([job("Sound Designer", "audio"), job("Coder", "programming")]),
    );
    let others = w.discord.posts("4");
    assert_eq!(others.len(), 1);
    assert_eq!(others[0]["embeds"][0]["title"], "🎯 Sound Designer");
    assert_eq!(others[0]["embeds"][0]["footer"]["text"], "Team: audio");
    let dev = w.discord.posts("2");
    assert_eq!(dev[0]["embeds"][0]["footer"]["text"], "Team: programming");
}

#[test]
fn cached_channel_skips_the_lookup_for_a_day() {
    // 8.4.15: a verified channel is reused for 24 h, then re-verified.
    let w = World::new();
    post_poster(&w, POSTER, json!([job("A", "art")]));
    post_poster(
        &w,
        "https://cdn.example.com/2.png",
        json!([job("B", "art")]),
    );
    assert_eq!(w.discord.calls(HttpMethod::Get, "/channels/1").len(), 1);
    w.clock.advance(25 * 3_600_000);
    post_poster(
        &w,
        "https://cdn.example.com/3.png",
        json!([job("C", "art")]),
    );
    assert_eq!(w.discord.calls(HttpMethod::Get, "/channels/1").len(), 2);
}

#[test]
fn channel_in_another_guild_is_refused() {
    let w = World::new();
    w.discord
        .channels
        .borrow_mut()
        .retain(|(id, _, _)| id != "1");
    w.discord.add_channel("1", "999", "elsewhere");
    post_poster(&w, POSTER, json!([job("A", "art")]));
    assert!(w
        .logs
        .contains("⚠️ Channel id 1 configured for team art belongs to a different guild"));
    assert!(notes(&summary(&w)).contains("No destination channel mapped for team `art`"));
}

#[test]
fn forbidden_channel_opens_its_breaker_and_drops_the_cache() {
    // 4.2: a 403 on a post stops further posts to that channel with the same STR-14 line.
    let w = World::new();
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_json(
            403,
            json!({"message": "Missing Permissions", "code": 50013}),
        )],
    );
    post_poster(
        &w,
        POSTER,
        json!([job("A", "art"), job("B", "art"), job("C", "dev")]),
    );
    assert_eq!(
        w.discord
            .calls(HttpMethod::Post, "/channels/1/messages")
            .len(),
        1
    );
    let n = notes(&summary(&w));
    assert!(n.contains(
        "Failed to post `A` to #art-jobs: 403 Forbidden (error code: 50013): Missing Permissions"
    ));
    assert!(n.contains(
        "Failed to post `B` to #art-jobs: 403 Forbidden (error code: 50013): Missing Permissions"
    ));
    assert_eq!(w.discord.posts("2").len(), 1);
    assert_eq!(
        w.store
            .int("SELECT COUNT(*) FROM channels WHERE team = 'art'"),
        0
    );
}

#[test]
fn unauthorized_bot_opens_the_dispatch_breaker() {
    // 4.2: a 401 stops every bot-route call; the remaining jobs get Python's lines.
    let w = World::new();
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_json(
            401,
            json!({"message": "401: Unauthorized", "code": 0}),
        )],
    );
    post_poster(
        &w,
        POSTER,
        json!([job("A", "art"), job("B", "art"), job("C", "dev")]),
    );
    assert_eq!(w.discord.all_posts().len(), 1);
    assert_eq!(
        w.logs
            .count("🔌 Discord refused the bot (401); no more calls in this dispatch"),
        1
    );
    let n = notes(&summary(&w));
    assert!(n.contains(
        "Failed to post `B` to #art-jobs: 401 Unauthorized (error code: 0): 401: Unauthorized"
    ));
    // The dev channel lookup failed the same way, without a call.
    assert!(n.contains("No destination channel mapped for team `dev`"));
    assert!(w.discord.calls(HttpMethod::Get, "/channels/2").is_empty());
}

#[test]
fn transient_5xx_is_retried_with_one_nonce() {
    // 4.2: channel POST 502, 502, 200 → posted once, same nonce each time.
    let w = World::new();
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_text(502, "bad"), discord_text(502, "bad")],
    );
    post_poster(&w, POSTER, json!([job("A", "art")]));
    let calls = w.discord.calls(HttpMethod::Post, "/channels/1/messages");
    assert_eq!(calls.len(), 3);
    assert!(calls.windows(2).all(|p| p[0].body == p[1].body));
    assert_eq!(summary(&w)["fields"][0]["value"], "1");
}

#[test]
fn long_rate_limit_continues_later() {
    // F6: a JSON 429 with Via and retry_after > 10 s → a delayed continuation that resumes the
    // job with its own reservation. The Store counts the stall (every finalize of the request
    // reads the count at `/plan`), so the continuation carries none.
    let w = World::new();
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_json(
            429,
            json!({"message": "You are being rate limited.", "retry_after": 30.0, "global": false}),
        )],
    );
    w.openai
        .push(openai_jobs(json!([job("A", "art"), job("B", "art")])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    w.drain_for(60_000);
    let continuation: Vec<(Message, u32)> = w
        .queues
        .sent_with_delay()
        .into_iter()
        .filter(|(m, _)| matches!(m, Message::Finalize { lease: Some(_), .. }))
        .collect();
    assert_eq!(continuation.len(), 1);
    match &continuation[0] {
        (Message::Finalize { stalls, .. }, delay) => {
            assert_eq!((*stalls, *delay), (0, 30));
        }
        _ => unreachable!(),
    }
    let stall = |column: &str| {
        w.store
            .int(&format!("SELECT {column} FROM requests WHERE id = '{id}'"))
    };
    assert_eq!((stall("stalls"), stall("stall_cursor")), (1, 0));
    // A dispatch waiting out a rate limit says so at INFO: the request, the wait, the stalls
    // counted toward the give-up (no token).
    assert_eq!(
        w.logs
            .at(Level::Info)
            .iter()
            .filter(|l| l.starts_with("⏳"))
            .collect::<Vec<_>>(),
        [&format!(
            "⏳ Request {id} waits 30s for Discord's rate limit (1/{MAX_STALLS})"
        )]
    );
    assert!(!w.logs.contains("itok"));
    w.drain();
    // The 429'd attempt, then A again (same nonce) and B.
    let calls = w.discord.calls(HttpMethod::Post, "/channels/1/messages");
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].body, calls[1].body);
    assert_eq!(summary(&w)["fields"][0]["value"], "2");
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn a_rate_limited_continuation_is_logged_at_info() {
    // A long 429 sends a continuation that waits Discord's `retry_after`; at the default
    // LOG_LEVEL (INFO) that wait was silent (the busy copies' line is DEBUG), so the runbook's
    // check for a live dispatching request could not see it. Each rate-limited continuation is
    // logged with the request, its wait and the stalls counted since the last post: one per
    // rate-limit window (the sender's redelivery meeting the same 429 again after its
    // continuation could not be sent shows the same count), 0 after a chunk that posted.
    let w = World::new();
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![
            discord_json(200, json!({"id": "1", "channel_id": "1"})),
            long_429(45.0),
            long_429(45.0),
            long_429(45.0),
            long_429(45.0),
        ],
    );
    w.openai.push(openai_jobs(json!([
        job("A", "art"),
        job("B", "art"),
        job("C", "art")
    ])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    // The first finalize posts A, meets a 429 at B: a continuation after a post (0 stalls).
    // That continuation meets one, but its own continuation's send fails; its redelivery meets
    // the same 429 again inside the window (1), and the next continuation one more after it
    // (2). Then B and C go out.
    let mut armed = false;
    let mut deliveries = 0;
    while w.state(&id) != "closed" {
        if !armed && w.logs.count("for Discord's rate limit") == 1 {
            w.queues.fail_next.set(1);
            armed = true;
        }
        w.step().expect("a message while the request is open");
        deliveries += 1;
        assert!(deliveries < 100, "message loop");
    }
    let lines: Vec<String> = w
        .logs
        .at(Level::Info)
        .into_iter()
        .filter(|l| l.starts_with("⏳"))
        .collect();
    assert_eq!(
        lines,
        [
            format!("⏳ Request {id} waits 45s for Discord's rate limit (0/{MAX_STALLS})"),
            format!("⏳ Request {id} waits 45s for Discord's rate limit (1/{MAX_STALLS})"),
            format!("⏳ Request {id} waits 45s for Discord's rate limit (2/{MAX_STALLS})"),
        ]
    );
    assert_eq!(summary(&w)["fields"][0]["value"], "3");
}

#[test]
fn a_rate_limited_dispatch_gives_up_six_windows_after_a_line_with_none_counted() {
    // The runbook's check for a live dispatching request reads the INFO line `⏳ Request {id}
    // waits {s}s for Discord's rate limit ({n}/5)`: the continuation comes back `s` seconds
    // later, and the dispatch gives up when the continuation sent after the fifth counted
    // window comes back, without posting. So after a line with `n`, a dispatch that keeps
    // meeting the 429 gives up 6 - n windows later (the runbook said 5 - n, one short). Here
    // the first post goes out and every later one gets a 120 s 429.
    let w = World::new();
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![
            discord_json(200, json!({"id": "1", "channel_id": "1"})),
            long_429(120.0),
            long_429(120.0),
            long_429(120.0),
            long_429(120.0),
            long_429(120.0),
            long_429(120.0),
        ],
    );
    w.openai.push(openai_jobs(json!([
        job("A", "art"),
        job("B", "art"),
        job("C", "art")
    ])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    let waits = |w: &World| -> Vec<String> {
        w.logs
            .at(Level::Info)
            .into_iter()
            .filter(|l| l.contains("for Discord's rate limit"))
            .collect()
    };
    let mut lines: Vec<(u64, String)> = Vec::new();
    let mut deliveries = 0;
    while w.state(&id) != "closed" {
        w.step().expect("a message while the request is open");
        for line in waits(&w).into_iter().skip(lines.len()) {
            lines.push((w.clock.now(), line));
        }
        deliveries += 1;
        assert!(deliveries < 100, "message loop");
    }
    let closed_at = w.clock.now();
    assert_eq!(lines.len(), 6, "{lines:?}");
    for (n, (at, line)) in lines.iter().enumerate() {
        assert_eq!(
            *line,
            format!("⏳ Request {id} waits 120s for Discord's rate limit ({n}/{MAX_STALLS})")
        );
        let windows = (closed_at - at) as f64 / 120_000.0;
        assert!(
            (windows - (6 - n) as f64).abs() < 0.05,
            "the give-up came {windows} windows after the line with {n}"
        );
    }
    assert_eq!(summary(&w)["fields"][0]["value"], "1");
    assert!(notes(&summary(&w))
        .contains("Discord kept rate-limiting the bot; 2 job(s) were not posted."));
}

#[test]
fn stalls_give_up_with_str_n13() {
    // F6 step 4: after 5 continuations without a post, the rest is reported, not posted.
    let w = World::new();
    w.openai
        .push(openai_jobs(json!([job("A", "art"), job("B", "art")])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    // Run the source phase only.
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"parse\""))
    {
        w.step();
    }
    // Replace the finalize with one that already stalled 5 times.
    w.queues
        .pending
        .borrow_mut()
        .retain(|q| !q.body.contains("\"finalize\""));
    let ctx = w.ctx();
    let body = serde_json::to_string(&Message::Finalize {
        v: 1,
        rid: id.clone(),
        lease: Some("L".into()),
        stalls: 5,
    })
    .unwrap();
    run(
        &w.clock,
        flow::consume(
            &ctx,
            ConsumerQueue::Dispatch,
            &body,
            &MessageMeta {
                id: "m".into(),
                attempts: 1,
            },
        ),
    );
    assert!(w.discord.all_posts().is_empty());
    assert!(notes(&summary(&w))
        .contains("Discord kept rate-limiting the bot; 2 job(s) were not posted."));
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn a_busy_copy_shares_the_stall_count_of_its_request() {
    // F6 step 4: the fifth continuation of a stall chain (stalls 5, as a continuation of the
    // previous version carries them) finds the request held by another finalize (its sender
    // took the lease back, or a retry took over), which may post jobs meanwhile. The copy it
    // sends of itself carries no count: the Store counts the stalls of every finalize of the
    // request, at the cursor. The copy used to carry the 5, and once it took the lease over it
    // gave up at once ("Discord kept rate-limiting the bot") although Discord was taking posts
    // again; here the Store counted no stall at the cursor, so the copy dispatches.
    let w = World::new();
    w.openai
        .push(openai_jobs(json!([job("A", "art"), job("B", "art")])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"parse\""))
    {
        w.step();
    }
    w.queues
        .pending
        .borrow_mut()
        .retain(|q| !q.body.contains("\"finalize\""));
    // Another finalize holds the lease.
    let ctx = w.ctx();
    run(
        &w.clock,
        StoreClient::new(&ctx.store).plan(&PlanRequest {
            rid: id.clone(),
            lease_id: "holder".into(),
            max_jobs: 36,
            one_copy: false,
        }),
    )
    .unwrap();
    let body = serde_json::to_string(&Message::Finalize {
        v: 1,
        rid: id.clone(),
        lease: Some("cont-5".into()),
        stalls: 5,
    })
    .unwrap();
    run(
        &w.clock,
        flow::consume(
            &ctx,
            ConsumerQueue::Dispatch,
            &body,
            &MessageMeta {
                id: "m5".into(),
                attempts: 1,
            },
        ),
    );
    let copy = w.queues.sent_messages().pop();
    let Some(Message::Finalize { stalls, .. }) = copy else {
        panic!("{copy:?}")
    };
    assert_eq!(stalls, 0);
    // The holder dies; once its lease expires, the copy dispatches both jobs.
    w.clock.advance(200_000);
    w.drain();
    assert_eq!(w.discord.posts("1").len(), 2);
    let embed = summary(&w);
    assert_eq!(embed["fields"][0]["value"], "2");
    assert!(
        !notes(&embed).contains("rate-limiting"),
        "{}",
        notes(&embed)
    );
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn a_busy_copy_takes_the_stall_count_over() {
    // The other side of the shared count: the Store counted 4 stalls at the cursor, and the
    // finalize that holds the request (a timer's) posts nothing before it dies. The busy
    // finalize's copy takes the count over instead of starting one: its 429 is the fifth stall,
    // and the finalize that plans next gives up (STR-N13), as one chain would have.
    let w = World::new();
    w.openai
        .push(openai_jobs(json!([job("A", "art"), job("B", "art")])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"parse\""))
    {
        w.step();
    }
    w.queues
        .pending
        .borrow_mut()
        .retain(|q| !q.body.contains("\"finalize\""));
    let ctx = w.ctx();
    let client = StoreClient::new(&ctx.store);
    // Four rate-limited chunks at job 0, each handed over to a continuation.
    let mut lease = "m-first".to_string();
    for _ in 0..4 {
        let PlanResponse::Ok(_) = run(
            &w.clock,
            client.plan(&PlanRequest {
                rid: id.clone(),
                lease_id: lease.clone(),
                max_jobs: 36,
                one_copy: false,
            }),
        )
        .unwrap() else {
            panic!("{lease} plans")
        };
        let answer = run(
            &w.clock,
            client.step(&StepRequest {
                rid: id.clone(),
                lease_id: lease.clone(),
                flush: true,
                handover: true,
                stall: true,
                ..StepRequest::default()
            }),
        )
        .unwrap();
        let StepResponse::Ok {
            lease: Some(next), ..
        } = answer
        else {
            panic!("{answer:?}")
        };
        lease = next;
        w.clock.advance(1_000);
    }
    // The last continuation's lease expires (its message was lost); a timer's finalize takes
    // the request over and holds it.
    w.clock.advance(200_000);
    let PlanResponse::Ok(holder) = run(
        &w.clock,
        client.plan(&PlanRequest {
            rid: id.clone(),
            lease_id: "timer-finalize".into(),
            max_jobs: 36,
            one_copy: false,
        }),
    )
    .unwrap() else {
        panic!("the timer's finalize plans")
    };
    assert_eq!(holder.stalls, Some(4));
    // A finalize finds it busy and sends a copy of itself, which carries no count.
    w.queues.pending.borrow_mut().push_back(Queued {
        queue: QueueName::Dispatch,
        body: Message::finalize(&id).outgoing(0).body,
        due_ms: w.clock.now(),
        id: "msg-late".into(),
        attempts: 0,
        dlq: false,
    });
    w.step();
    let copy = w.queues.sent_messages().pop();
    assert!(
        matches!(&copy, Some(Message::Finalize { lease: Some(l), stalls: 0, .. }) if l.starts_with("copy-")),
        "{copy:?}"
    );
    // The holder died at its first job: once its lease expires, the copy dispatches, meets one
    // more long 429, and the finalize after it gives up.
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![long_429(30.0)],
    );
    w.clock.advance(200_000);
    w.drain();
    // The timer's finalize died with its chunk open, so the give-up names job A (it may have
    // been posted) and counts job B.
    assert_eq!(w.discord.posts("1").len(), 1);
    let notes = notes(&summary(&w));
    assert!(
        notes.contains("Failed to post `A` to #art-jobs: Discord kept rate-limiting the bot")
            && notes.contains("Discord kept rate-limiting the bot; 1 job(s) were not posted."),
        "{notes}"
    );
    assert_eq!(w.state(&id), "closed");
}

fn long_429(retry_after: f64) -> DiscordReply {
    discord_json(
        429,
        json!({"message": "You are being rate limited.", "retry_after": retry_after, "global": false}),
    )
}

/// A post of 2 art jobs whose channel posts all get a 429 with `retry_after` seconds, run for
/// at most 6 hours after its first handover. `second`: one more finalize, sent without a
/// lease (as a timer, a duplicate or the DLQ sends one), arrives 30 s after that handover;
/// without it, the 13-minute summary timer's finalize is the other one. Returns the world,
/// the request id and the deliveries after the first handover.
fn persistent_429s(retry_after: f64, second: bool) -> (World, String, usize) {
    let w = World::new();
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        (0..400).map(|_| long_429(retry_after)).collect(),
    );
    w.openai
        .push(openai_jobs(json!([job("A", "art"), job("B", "art")])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while !w
        .queues
        .sent_messages()
        .iter()
        .any(|m| matches!(m, Message::Finalize { lease: Some(l), .. } if l.starts_with("cont-")))
    {
        w.step().expect("a message before the first handover");
    }
    if second {
        w.queues.pending.borrow_mut().push_back(Queued {
            queue: QueueName::Dispatch,
            body: Message::finalize(&id).outgoing(0).body,
            due_ms: w.clock.now() + 30_000,
            id: "msg-second".into(),
            attempts: 0,
            dlq: false,
        });
    }
    let horizon = w.clock.now() + 6 * 3_600_000;
    let mut deliveries = 0;
    while w.state(&id) != "closed" && w.clock.now() < horizon {
        if w.step().is_none() {
            break;
        }
        deliveries += 1;
    }
    (w, id, deliveries)
}

#[test]
fn persistent_long_429s_end_in_a_give_up_whatever_finalize_takes_over() {
    // F6 step 4 (STR-N13): Discord keeps answering the channel posts with a 429 whose
    // retry_after outlasts the 180 s lease, and a second finalize of the request exists (a
    // duplicate, or only the 13-minute timer's). With retry_after under twice the lease, each
    // continuation lands while the other finalize's fresh lease holds the request: it is busy,
    // and its copy takes over once that lease expires. When each finalize kept its own count,
    // the copies started theirs at 0 and the two chains reset each other: the request kept
    // posting into the 429s for hours (about 120 posts in 6 h) without giving up. The Store
    // counts the stalls of every finalize of the request: five rate-limit windows, whichever
    // finalize met them, then the next one gives up. The copy that takes over inside a window
    // meets the same 429 again, which is not counted twice, so a window can cost two posts.
    // Retry-afters outside that range are checked too.
    for (retry_after, second) in [
        (181.0, true),
        (200.0, true),
        (240.0, true),
        (300.0, true),
        (359.0, true),
        (200.0, false),
        (300.0, false),
        (30.0, true),
        (150.0, true),
        (179.0, false),
        (361.0, true),
        (600.0, false),
    ] {
        let (w, id, deliveries) = persistent_429s(retry_after, second);
        let case = format!("retry_after {retry_after} s, second finalize {second}");
        let posts = w.discord.posts("1").len();
        assert_eq!(
            w.state(&id),
            "closed",
            "{case}: still dispatching after 6 h, {posts} posts, {deliveries} deliveries"
        );
        assert_eq!(
            w.store.int(&format!(
                "SELECT req_stalls FROM requests WHERE id = '{id}'"
            )),
            i64::from(MAX_STALLS),
            "{case}"
        );
        assert!(
            (usize::from(MAX_STALLS)..=2 * usize::from(MAX_STALLS)).contains(&posts),
            "{case}: {posts} posts"
        );
        let outcomes = w
            .store
            .text(&format!("SELECT outcomes FROM requests WHERE id = '{id}'"));
        assert!(
            outcomes.contains("Discord kept rate-limiting the bot; 2 job(s) were not posted."),
            "{case}: {outcomes}"
        );
        assert!(deliveries < 60, "{case}: {deliveries} deliveries");
    }
}

/// A post of 2 art jobs whose first two channel posts get a 120 s 429, run until both were
/// tried; `fault` breaks the first rate-limited handover. Returns the world and the request.
fn one_window(fault: impl Fn(&World)) -> (World, String) {
    let w = World::new();
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![long_429(120.0), long_429(120.0)],
    );
    w.openai
        .push(openai_jobs(json!([job("A", "art"), job("B", "art")])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    let mut armed = false;
    let mut deliveries = 0;
    while w.discord.posts("1").len() < 2 {
        if !armed
            && w.queues
                .pending
                .borrow()
                .iter()
                .any(|q| q.body.contains("\"finalize\""))
        {
            fault(&w);
            armed = true;
        }
        w.step().expect("a message before the second post");
        deliveries += 1;
        assert!(deliveries < 200, "message loop");
    }
    (w, id)
}

#[test]
fn a_rate_limit_window_counts_one_stall_whoever_meets_its_429_again() {
    // F6 step 4 (STR-N13): a long 429 is a stall, and the dispatch gives up after 5 of them
    // without a post. The rate-limited handover was counted before its continuation went out,
    // so when the continuation could not be sent, or the handover's answer was lost, the
    // sender's redelivery took the lease back 15 s later, met the same 429 again inside its
    // window and counted a second stall: under such faults the 5 stalls were spent in about a
    // minute, without waiting out `retry_after`. The Store counts one stall per rate-limit
    // window now (the continuation's wait), whichever finalize meets its 429.
    let stalls = |w: &World, id: &str| {
        let column = |name: &str| {
            w.store
                .int(&format!("SELECT {name} FROM requests WHERE id = '{id}'"))
        };
        (column("stalls"), column("req_stalls"))
    };
    // The continuation's send fails before it goes out.
    let (w, id) = one_window(|w| w.queues.fail_next.set(1));
    assert_eq!(w.logs.count("Transient error in finalize"), 1);
    assert_eq!(stalls(&w, &id), (1, 1));
    // The handover applied, but its answer was lost.
    let (lost, lost_id) = one_window(|w| {
        w.store
            .lose_answer_of
            .borrow_mut()
            .push("\"stall\":true".into())
    });
    assert_eq!(lost.logs.count("Transient error in finalize"), 1);
    assert_eq!(stalls(&lost, &lost_id), (1, 1));
    // After the window, both dispatches post their two jobs.
    for (w, id) in [(&w, &id), (&lost, &lost_id)] {
        w.drain();
        assert_eq!(summary(w)["fields"][0]["value"], "2");
        assert_eq!(w.state(id), "closed");
        assert_eq!(w.discord.posts("1").len(), 4);
    }
}

#[test]
fn poison_skips_do_not_restart_the_stall_count() {
    // F6 step 4 (STR-N13): the dispatch gives up after 5 rate-limited continuations without a
    // post, counted for the request since its last post. The count was kept with the cursor,
    // so a job that moved the cursor without a post started it again: here every channel post
    // gets a long 429, and after 4 stalls at a job two deliveries die at its reservation, so the
    // job is skipped as poison. The dispatch went on with 4 + 4 + 5 rate-limited chunks (two
    // poison skips) before giving up, and with persistent 429s and dying deliveries for hours.
    // The fifth stall since the last post gives up now, whatever job it met.
    let w = World::new();
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        (0..200).map(|_| long_429(30.0)).collect(),
    );
    w.openai.push(openai_jobs(json!([
        job("A", "art"),
        job("B", "art"),
        job("C", "art")
    ])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    let cursor = || {
        w.store
            .int(&format!("SELECT cursor FROM requests WHERE id = '{id}'"))
    };
    let mut armed = Vec::new();
    let (mut posts_before_job, mut posts_prev, mut last_cursor) = (0, 0, 0);
    let mut deliveries = 0;
    while w.state(&id) != "closed" {
        w.step().expect("a message while the request is open");
        deliveries += 1;
        assert!(deliveries < 500, "message loop");
        let posts = w.discord.posts("1").len();
        let at = cursor();
        if at != last_cursor {
            last_cursor = at;
            posts_before_job = posts_prev;
        }
        posts_prev = posts;
        // 4 rate-limited chunks at this job: its next two deliveries die at its reservation.
        if at < 2 && posts - posts_before_job >= 4 && !armed.contains(&at) {
            armed.push(at);
            for _ in 0..2 {
                w.store
                    .fail_body
                    .borrow_mut()
                    .push(format!("\"reserve\":{{\"seq\":{at}"));
            }
        }
    }
    assert_eq!(w.discord.posts("1").len(), usize::from(MAX_STALLS));
    assert_eq!(w.logs.count("🧨 Skipped job"), 1);
    let outcomes = w
        .store
        .text(&format!("SELECT outcomes FROM requests WHERE id = '{id}'"));
    assert!(
        outcomes.contains("Discord kept rate-limiting the bot; 2 job(s) were not posted."),
        "{outcomes}"
    );
}

#[test]
fn an_older_store_leaves_the_stall_count_in_the_messages() {
    // A Store of the previous version answers `/v1/plan` without `stalls` (and ignores the
    // step's `stall`): the count travels in the continuations, as it did. Each continuation of
    // a chunk that posted nothing carries one more, and the sixth finalize gives up.
    let w = World::new();
    w.store
        .strip
        .borrow_mut()
        .push(("plan".into(), "stalls".into()));
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        (0..10).map(|_| long_429(30.0)).collect(),
    );
    w.openai
        .push(openai_jobs(json!([job("A", "art"), job("B", "art")])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    w.drain();
    let carried: Vec<u8> = w
        .queues
        .sent_messages()
        .iter()
        .filter_map(|m| match m {
            Message::Finalize {
                lease: Some(l),
                stalls,
                ..
            } if l.starts_with("cont-") => Some(*stalls),
            _ => None,
        })
        .collect();
    assert_eq!(carried, [1, 2, 3, 4, 5]);
    assert_eq!(w.discord.posts("1").len(), usize::from(MAX_STALLS));
    assert!(notes(&summary(&w))
        .contains("Discord kept rate-limiting the bot; 2 job(s) were not posted."));
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn a_stall_continuation_does_not_give_up_after_its_sender_took_the_lease_back_and_posted() {
    // F6 step 4 with a take-back: a finalize at its fourth stall (a continuation of the
    // previous version carried the count) meets a long 429 and hands over; the continuation
    // carried that stall count + 1 = 5. The sender's ack is lost, its redelivery takes the
    // lease back (its continuation has not started), Discord takes posts again (A, then B),
    // and the commit of B fails, so the redelivery dies holding the lease; the DLQ releases it.
    // The continuation, delivered before the DLQ's retry, used to give up at once with its
    // stale 5: "Failed to post `B`…: Discord kept rate-limiting the bot" and C never posted,
    // although every post since the 429 went out. The count is the Store's, at the cursor:
    // the posts moved the cursor, so the continuation dispatches B (its own reservation, the
    // same nonce) and C, and the summary lists all three.
    let w = World::new();
    let job_at = |title: &str| json!({"job_title": title, "company_name": "Pixel Forge", "team": "art", "job_url": format!("https://jobs.example.com/{title}")});
    w.openai
        .push(openai_jobs(json!([job_at("A"), job_at("B"), job_at("C")])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"parse\""))
    {
        w.step();
    }
    w.queues
        .pending
        .borrow_mut()
        .retain(|q| !q.body.contains("\"finalize\""));
    let ctx = w.ctx();
    let deliver = |queue: ConsumerQueue, body: &str, mid: &str, attempts: u32| -> Disposition {
        run(
            &w.clock,
            flow::consume(
                &ctx,
                queue,
                body,
                &MessageMeta {
                    id: mid.into(),
                    attempts,
                },
            ),
        )
    };
    let sender = serde_json::to_string(&Message::Finalize {
        v: 1,
        rid: id.clone(),
        lease: Some("retry-9".into()),
        stalls: 4,
    })
    .unwrap();
    // 1. Job A gets a long 429: the sender hands over.
    w.discord
        .script(HttpMethod::Post, "/channels/", vec![long_429(12.5)]);
    assert_eq!(
        deliver(ConsumerQueue::Dispatch, &sender, "m-s", 1),
        Disposition::Ack
    );
    let cont = w
        .queues
        .sent_messages()
        .into_iter()
        .rev()
        .find(|m| matches!(m, Message::Finalize { lease: Some(l), .. } if l.starts_with("cont-")))
        .expect("a continuation");
    let cont_body = serde_json::to_string(&cont).unwrap();
    w.queues.pending.borrow_mut().clear();
    // 2. The sender's redelivery takes the lease back, posts A and B, and dies at B's commit.
    w.store
        .fail_body
        .borrow_mut()
        .push("\"seq\":1,\"kind\":\"posted\"".into());
    let second = deliver(ConsumerQueue::Dispatch, &sender, "m-s", 2);
    assert!(matches!(second, Disposition::Retry { .. }), "{second:?}");
    assert_eq!(w.discord.posts("1").len(), 3, "the 429, then A and B");
    // 3. Its dead letter holds the lease: released, with one retry.
    w.clock.advance(60_000);
    assert_eq!(
        deliver(ConsumerQueue::Dlq, &sender, "m-s", 1),
        Disposition::Ack
    );
    // 4. The continuation comes before the retry.
    w.clock.advance(1_000);
    deliver(ConsumerQueue::Dispatch, &cont_body, "m-c", 1);
    let embed = summary(&w);
    let text = format!("{} {}", embed["description"], notes(&embed));
    assert!(
        !text.contains("Discord kept rate-limiting"),
        "a stale stall count gave the request up: {text}"
    );
    assert_eq!(embed["fields"][0]["value"], "3", "{text}");
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn many_jobs_continue_in_chunks() {
    // F6 step 5.7: 36 jobs per chunk, then a continuation with the same lease; one summary.
    let w = World::with_config(test_config(&[
        ("MAX_JOBS_PER_SOURCE", "80"),
        ("MAX_JOBS_PER_REQUEST", "100"),
    ]));
    let jobs: Vec<Value> = (0..40).map(|i| json!({"job_title": format!("Job {i}"), "company_name": "C", "team": "art", "job_url": format!("https://jobs.example.com/{i}")})).collect();
    w.openai.push(openai_jobs(Value::Array(jobs)));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    // The 48-call budget keeps 20 calls in reserve: the first chunk stops after 28 jobs (one
    // channel lookup and 27 posts... plus the 28th post leaves 19), then continues.
    while !w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"lease\""))
    {
        w.step().expect("a continuation");
    }
    assert_eq!(w.discord.posts("1").len(), 28);
    w.drain();
    assert_eq!(w.discord.posts("1").len(), 40);
    assert_eq!(w.discord.patches().len(), 1);
    assert_eq!(summary(&w)["fields"][0]["value"], "40");
    let continuations = w
        .queues
        .sent_messages()
        .into_iter()
        .filter(|m| matches!(m, Message::Finalize { lease: Some(_), .. }))
        .count();
    assert_eq!(continuations, 1);
    assert_eq!(w.state(&id), "closed");
    // A continuation for the call budget is not a rate limit: no INFO line about one.
    assert!(!w.logs.contains("for Discord's rate limit"));
}

#[test]
fn request_job_cap_note() {
    // B1: MAX_JOBS_PER_REQUEST with STR-N11.
    let w = World::with_config(test_config(&[("MAX_JOBS_PER_REQUEST", "2")]));
    post_poster(
        &w,
        POSTER,
        json!([job("A", "art"), job("B", "art"), job("C", "art")]),
    );
    assert_eq!(w.discord.posts("1").len(), 2);
    assert!(notes(&summary(&w))
        .contains("Only the first 2 jobs were processed; 1 extra job(s) were ignored."));
}

#[test]
fn poison_job_is_skipped_after_two_crashes() {
    // M3: chunk-crash detection gives poison_seq; the job gets STR-N3b and an ERROR.
    let w = World::new();
    w.openai.push(openai_jobs(json!([
        job("Poison", "art"),
        job("Fine", "art")
    ])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"parse\""))
    {
        w.step();
    }
    // Two crashed deliveries of the same finalize (planned, never flushed).
    let ctx = w.ctx();
    for _ in 0..2 {
        let p = run(
            &w.clock,
            StoreClient::new(&ctx.store).plan(&PlanRequest {
                rid: id.clone(),
                lease_id: "msg-crash".into(),
                max_jobs: 36,
                one_copy: false,
            }),
        )
        .unwrap();
        assert!(matches!(p, PlanResponse::Ok(_)));
    }
    w.queues
        .pending
        .borrow_mut()
        .retain(|q| !q.body.contains("\"finalize\""));
    let body = serde_json::to_string(&Message::finalize(&id)).unwrap();
    run(
        &w.clock,
        flow::consume(
            &ctx,
            ConsumerQueue::Dispatch,
            &body,
            &MessageMeta {
                id: "msg-crash".into(),
                attempts: 3,
            },
        ),
    );
    let posts = w.discord.all_posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["embeds"][0]["title"], "🎨 Fine");
    assert!(w
        .logs
        .at(Level::Error)
        .iter()
        .any(|l| l.starts_with("🧨 Skipped job 0 of request")));
    assert!(notes(&summary(&w)).contains(&format!(
        "Couldn't post a job from {POSTER} because of an internal error."
    )));
}

#[test]
fn late_source_is_still_posted_without_a_late_patch() {
    // P1, D7: the interim at 13 min; a source finishing after the token expired still posts,
    // and the summary is logged instead of sent.
    let w = World::new();
    w.openai
        .on("first.png", vec![openai_jobs(json!([job("Early", "art")]))]);
    w.openai
        .on("second.png", vec![openai_jobs(json!([job("Late", "dev")]))]);
    let (id, _) = w
        .post("image: https://cdn.example.com/first.png image: https://cdn.example.com/second.png");
    // Hold the second source until T0 + 16 min.
    for q in w.queues.pending.borrow_mut().iter_mut() {
        if q.body.contains("second.png") {
            q.due_ms = START_MS + 16 * 60_000;
        }
    }
    w.drain();
    let patches = w.discord.patches();
    assert_eq!(patches.len(), 1);
    assert_eq!(
        patches[0]["embeds"][0]["title"],
        "⏳ Job posting in progress"
    );
    assert_eq!(
        patches[0]["embeds"][0]["description"],
        "Still processing 1 of 2 link(s). Jobs found there will still be posted to the team channels, but this message may not be updated (Discord allows 15 minutes)."
    );
    assert!(w.logs.contains(&format!(
        "⏰ Request {id} still collecting at 13 min: 1/2 source(s) done"
    )));
    assert_eq!(w.discord.all_posts().len(), 2);
    assert!(w
        .logs
        .contains("⚠️ Interaction expired before followup could be sent"));
    assert!(w.logs.contains(&format!(
        "🧾 Summary for interaction {id} not delivered: posted=2 issues=0"
    )));
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn hard_stop_abandons_and_posts_what_was_found() {
    // D7: at T0 + 2 h collection stops; abandoned sources get STR-N2; found jobs are posted.
    let w = World::new();
    w.openai
        .on("first.png", vec![openai_jobs(json!([job("Early", "art")]))]);
    let (id, _) = w
        .post("image: https://cdn.example.com/first.png image: https://cdn.example.com/second.png");
    for q in w.queues.pending.borrow_mut().iter_mut() {
        if q.body.contains("second.png") {
            q.due_ms = START_MS + 3 * 3_600_000;
        }
    }
    w.drain();
    assert!(w.logs.contains(&format!(
        "⏰ Request {id}: 1 source(s) did not finish by the hard deadline"
    )));
    assert_eq!(w.discord.all_posts().len(), 1);
    // The late message stopped at source_start (ended): no OpenAI call for it.
    assert_eq!(w.openai.requests.borrow().len(), 1);
    assert_eq!(w.state(&id), "closed");
    assert!(w
        .store
        .text(&format!("SELECT issues FROM sources WHERE request_id = '{id}' AND idx = 1"))
        .contains("Processing did not finish in time for https://cdn.example.com/second.png; nothing was posted from it."));
}

#[test]
fn dead_letters_end_sources_and_finalizes() {
    // F10: a source message that keeps failing ends with STR-N3; the summary still comes.
    let w = World::new();
    {
        let mut f = w.store.fail.borrow_mut();
        for _ in 0..5 {
            f.push("source_start".into());
        }
    }
    let (id, _) = w.post(&format!("image: {POSTER}"));
    w.drain();
    assert!(w.logs.contains(&format!(
        "🪦 Dead-lettered parse for request {id} after 5 deliveries"
    )));
    assert_eq!(w.store.count("source_start"), 5);
    assert!(notes(&summary(&w)).contains(&format!(
        "Couldn't process {POSTER} because of an internal error."
    )));
    assert_eq!(w.state(&id), "closed");
    // A finalize that keeps failing gets one more try, then the request is closed silently.
    let w = World::new();
    w.openai.push(openai_jobs(json!([job("A", "art")])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    {
        let mut f = w.store.fail.borrow_mut();
        for _ in 0..10 {
            f.push("plan".into());
        }
    }
    w.drain();
    assert!(w.logs.contains(&format!("🪦 Gave up on request {id}")));
    assert_eq!(w.state(&id), "closed");
    assert!(w.discord.all_posts().is_empty());
}

#[test]
fn transient_store_error_is_retried() {
    let w = World::new();
    w.store.fail.borrow_mut().push("plan".into());
    let id = post_poster(&w, POSTER, json!([job("A", "art")]));
    assert!(w.logs.contains(&format!("⚠️ Transient error in finalize for request {id}: store: injected failure on plan; retrying in 15s")));
    assert_eq!(w.discord.all_posts().len(), 1);
    assert_eq!(w.state(&id), "closed");
}

#[test]
fn transport_errors_on_the_channel_lookup_are_reported() {
    let w = World::new();
    let timeouts: Vec<DiscordReply> = (0..5)
        .map(|_| Err(TransportError::timeout("timed out after 10000 ms")))
        .collect();
    w.discord.script(HttpMethod::Get, "/channels/1", timeouts);
    post_poster(&w, POSTER, json!([job("A", "art")]));
    assert!(w.logs.contains("⚠️ Failed HTTP fetch for channel 1 team art in guild 123: Discord request failed: timed out after 10000 ms"));
    assert!(notes(&summary(&w)).contains("No destination channel mapped for team `art`"));
}

#[test]
fn one_transient_error_on_the_channel_lookup_spares_the_rest_of_the_team() {
    // Python looks the channel up for every job: a lookup that failed transiently (one 503,
    // which bot routes do not retry) is tried again for the next job of the team.
    let w = World::new();
    w.discord.script(
        HttpMethod::Get,
        "/channels/1",
        vec![discord_text(503, "busy")],
    );
    post_poster(
        &w,
        POSTER,
        json!([job("A", "art"), job("B", "art"), job("C", "art")]),
    );
    assert_eq!(w.discord.calls(HttpMethod::Get, "/channels/1").len(), 2);
    let titles: Vec<Value> = w
        .discord
        .posts("1")
        .iter()
        .map(|p| p["embeds"][0]["title"].clone())
        .collect();
    assert_eq!(titles, [json!("🎨 B"), json!("🎨 C")]);
    assert_eq!(
        w.logs.count(
            "⚠️ Failed HTTP fetch for channel 1 team art in guild 123: 503 Service Unavailable"
        ),
        1
    );
    assert_eq!(
        w.logs.count("🏷️ Missing channel for team art in guild 123"),
        1
    );
    let s = summary(&w);
    assert_eq!(s["fields"][0]["value"], "2");
    assert_eq!(
        notes(&s)
            .matches("No destination channel mapped for team `art`")
            .count(),
        1
    );
}

#[test]
fn a_missing_channel_is_reported_for_every_job_after_one_lookup() {
    // A definitive failure (404) is remembered for the invocation: every job still gets the
    // warning, the routing line and STR-13, as Python's per-job lookup gives, from one call.
    let w = World::with_config(test_config(&[(
        "JOB_TEAM_CHANNEL_IDS",
        "art:99,dev:2,game_design:3,others:4",
    )]));
    post_poster(
        &w,
        POSTER,
        json!([job("A", "art"), job("B", "art"), job("C", "art")]),
    );
    assert!(w.discord.all_posts().is_empty());
    assert_eq!(w.discord.calls(HttpMethod::Get, "/channels/99").len(), 1);
    assert_eq!(
        w.logs
            .count("⚠️ Channel id 99 for team art not found in guild 123"),
        3
    );
    assert_eq!(
        w.logs.count("🏷️ Missing channel for team art in guild 123"),
        3
    );
    assert_eq!(
        notes(&summary(&w))
            .matches("No destination channel mapped for team `art`")
            .count(),
        3
    );
}

#[test]
fn extra_configured_teams_never_receive_posts() {
    // Q4 kept: `audio:5` is listed by status but `post` routes `audio` to `others`.
    let w = World::with_config(test_config(&[(
        "JOB_TEAM_CHANNEL_IDS",
        "art:1,dev:2,game_design:3,others:4,audio:5",
    )]));
    w.discord.add_channel("4", GUILD, "others");
    w.discord.add_channel("5", GUILD, "audio");
    post_poster(&w, POSTER, json!([job("Sound Designer", "audio")]));
    assert!(w.discord.posts("5").is_empty());
    assert_eq!(w.discord.posts("4").len(), 1);
}

#[test]
fn every_attempt_has_the_ten_second_timeout() {
    // 8.4.10: 10 s per attempt on bot and webhook routes.
    let w = World::new();
    post_poster(&w, POSTER, json!([job("A", "art")]));
    let requests = w.discord.requests.borrow();
    assert!(requests.len() >= 3);
    assert!(requests.iter().all(|r| r.timeout_ms == 10_000));
}

#[test]
fn a_job_missing_from_its_chunk_is_reported() {
    let w = World::new();
    w.openai
        .push(openai_jobs(json!([job("A", "art"), job("B", "art")])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"parse\""))
    {
        w.step();
    }
    // Corrupt the stored array: one job left for a job_count of 2.
    w.store
        .store
        .sql()
        .exec(&format!("UPDATE sources SET jobs = '[{{\"job_title\": \"A\", \"team\": \"art\"}}]' WHERE request_id = '{id}'"), &[])
        .unwrap();
    w.drain();
    assert_eq!(w.discord.all_posts().len(), 1);
    assert!(notes(&summary(&w)).contains(&format!(
        "Couldn't post a job from {POSTER} because of an internal error."
    )));
    assert_eq!(w.state(&id), "closed");
}

/// A one-job post (`Env`, team art) whose first finalize delivery reserved the job, posted it
/// and died before its commit. Returns the request id and the finalize message, taken off
/// the queue.
fn posted_then_crashed(w: &World, j: &Value) -> (String, Queued) {
    w.openai.push(openai_jobs(json!([j.clone()])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"parse\""))
    {
        w.step();
    }
    let stored: Value = serde_json::from_str(&w.store.text(&format!(
        "SELECT jobs FROM sources WHERE request_id = '{id}'"
    )))
    .unwrap();
    let keys = lookup_keys(&JobPosting::from_dict(&stored[0]));
    let finalize = {
        let mut pending = w.queues.pending.borrow_mut();
        let i = pending
            .iter()
            .position(|q| q.body.contains("\"finalize\""))
            .unwrap();
        pending.remove(i).unwrap()
    };
    let ctx = w.ctx();
    let client = StoreClient::new(&ctx.store);
    run(
        &w.clock,
        client.plan(&PlanRequest {
            rid: id.clone(),
            lease_id: finalize.id.clone(),
            max_jobs: 36,
            one_copy: false,
        }),
    )
    .unwrap();
    run(
        &w.clock,
        client.step(&StepRequest {
            rid: id.clone(),
            lease_id: finalize.id.clone(),
            reserve: Some(StepReserve { seq: 0, keys }),
            ..StepRequest::default()
        }),
    )
    .unwrap();
    (id, finalize)
}

#[test]
fn a_rate_limited_give_up_after_a_crash_keeps_the_reservation() {
    // F6 step 4, 2.5: a delivery posted job 0 and died before the commit; every re-post under
    // the same nonce is then rate-limited (long 429s) until the dispatch gives up after 5
    // continuations without a post. The job may be in the channel: it keeps its reservation
    // (another request posting it right after reports a duplicate instead of posting it a
    // second time) and the summary names it, as a failed re-post after a crash is named.
    let w = World::new();
    let j = json!({"job_title": "Env", "company_name": "Pixel Forge", "team": "art", "job_url": "https://jobs.example.com/env"});
    let (id, finalize) = posted_then_crashed(&w, &j);
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        (0..5)
            .map(|_| {
                discord_json(
                    429,
                    json!({"message": "You are being rate limited.", "retry_after": 12.5, "global": false}),
                )
            })
            .collect(),
    );
    // The finalize is delivered again: its re-post and the four continuations' are
    // rate-limited, and the fifth continuation gives up.
    w.queues.pending.borrow_mut().push_back(Queued {
        attempts: 1,
        due_ms: w.clock.now() + 15_000,
        ..finalize
    });
    w.drain();
    assert_eq!(w.state(&id), "closed");
    assert_eq!(w.discord.posts("1").len(), 5);
    let notes = notes(&summary(&w));
    assert!(
        notes.contains("Failed to post `Env` to #art-jobs: Discord kept rate-limiting the bot"),
        "{notes}"
    );
    assert!(!notes.contains("job(s) were not posted"), "{notes}");
    assert_eq!(
        w.store.int("SELECT COUNT(*) FROM history WHERE state = 0"),
        1
    );
    // Another request with the same job, a minute later: a duplicate, not a second post.
    w.clock.advance(60_000);
    post_poster(&w, "https://cdn.example.com/other.png", json!([j]));
    assert!(w.logs.contains("🔁 Duplicate job ignored: 'Env'"));
    assert_eq!(w.discord.posts("1").len(), 5);
}

/// Long 429s on every post to `channel` (5: the re-post and those of four continuations).
fn rate_limit_posts(w: &World, channel: &str) {
    w.discord.script(
        HttpMethod::Post,
        &format!("/channels/{channel}/messages"),
        (0..5)
            .map(|_| {
                discord_json(
                    429,
                    json!({"message": "You are being rate limited.", "retry_after": 12.5, "global": false}),
                )
            })
            .collect(),
    );
}

/// The give-up kept job `seq`'s reservation and named `title` in the summary, and a request
/// with the same job a minute later reports a duplicate instead of posting it again.
fn give_up_kept(w: &World, id: &str, seq: u32, title: &str, job: &Value, channel: &str) {
    assert_eq!(w.state(id), "closed");
    let embed = summary(w);
    let notes = notes(&embed);
    assert!(
        notes.contains(&format!(
            "Failed to post `{title}` to #dev-jobs: Discord kept rate-limiting the bot"
        )),
        "{notes}"
    );
    assert!(!notes.contains("job(s) were not posted"), "{notes}");
    assert_eq!(
        w.store.int(&format!(
            "SELECT COUNT(*) FROM history WHERE state = 0 AND owner = '{id}:{seq}'"
        )),
        1,
        "the reservation of job {seq} was deleted"
    );
    let before = w.discord.posts(channel).len();
    w.clock.advance(60_000);
    post_poster(w, "https://cdn.example.com/other.png", json!([job.clone()]));
    assert!(w
        .logs
        .contains(&format!("🔁 Duplicate job ignored: '{title}'")));
    assert_eq!(w.discord.posts(channel).len(), before);
}

#[test]
fn a_rate_limited_give_up_after_a_death_past_the_plan_cursor_keeps_the_reservation() {
    // F6 step 4, 2.5: the first delivery planned at job 0, posted it, committed it together
    // with job 1's reservation, posted job 1 and died before that commit. Its redelivery plans
    // at job 1, and every re-post of job 1 is rate-limited until the dispatch gives up. The
    // death happened at job 1 although the dead delivery planned at job 0: job 1 may be in its
    // channel, so it keeps its reservation and the summary names it.
    let w = World::new();
    let j0 = json!({"job_title": "J0", "company_name": "Pixel Forge", "team": "art", "job_url": "https://jobs.example.com/j0"});
    let j1 = json!({"job_title": "J1", "company_name": "Pixel Forge", "team": "dev", "job_url": "https://jobs.example.com/j1"});
    w.openai.push(openai_jobs(json!([j0.clone(), j1.clone()])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"parse\""))
    {
        w.step();
    }
    let stored: Value = serde_json::from_str(&w.store.text(&format!(
        "SELECT jobs FROM sources WHERE request_id = '{id}'"
    )))
    .unwrap();
    let keys0 = lookup_keys(&JobPosting::from_dict(&stored[0]));
    let keys1 = lookup_keys(&JobPosting::from_dict(&stored[1]));
    let finalize = {
        let mut pending = w.queues.pending.borrow_mut();
        let i = pending
            .iter()
            .position(|q| q.body.contains("\"finalize\""))
            .unwrap();
        pending.remove(i).unwrap()
    };
    let ctx = w.ctx();
    let client = StoreClient::new(&ctx.store);
    let step = |request: StepRequest| run(&w.clock, client.step(&request)).unwrap();
    run(
        &w.clock,
        client.plan(&PlanRequest {
            rid: id.clone(),
            lease_id: finalize.id.clone(),
            max_jobs: 36,
            one_copy: false,
        }),
    )
    .unwrap();
    step(StepRequest {
        rid: id.clone(),
        lease_id: finalize.id.clone(),
        reserve: Some(StepReserve {
            seq: 0,
            keys: keys0.clone(),
        }),
        ..StepRequest::default()
    });
    step(StepRequest {
        rid: id.clone(),
        lease_id: finalize.id.clone(),
        done: Some(StepDone {
            seq: 0,
            kind: DoneKind::Posted,
            key: keys0.first().cloned(),
            line: "• J0 @ Pixel Forge → <#1>".into(),
        }),
        reserve: Some(StepReserve {
            seq: 1,
            keys: keys1,
        }),
        ..StepRequest::default()
    });
    // Job 1 went out to channel 2, then the invocation died.
    rate_limit_posts(&w, "2");
    w.queues.pending.borrow_mut().push_back(Queued {
        attempts: 1,
        due_ms: w.clock.now() + 15_000,
        ..finalize
    });
    w.drain();
    assert_eq!(w.discord.posts("2").len(), 5);
    give_up_kept(&w, &id, 1, "J1", &j1, "2");
}

#[test]
fn a_rate_limited_give_up_after_a_failed_commit_keeps_the_reservation() {
    // The same without a kill: the first delivery posts both jobs, and the Store call that
    // commits job 1 fails before it applies, so the delivery ends with an error after posting
    // job 1. Its redelivery's re-posts of job 1 are rate-limited until the dispatch gives up.
    let w = World::new();
    let j0 = json!({"job_title": "J0", "company_name": "Pixel Forge", "team": "art", "job_url": "https://jobs.example.com/j0"});
    let j1 = json!({"job_title": "J1", "company_name": "Pixel Forge", "team": "dev", "job_url": "https://jobs.example.com/j1"});
    w.openai.push(openai_jobs(json!([j0, j1.clone()])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"parse\""))
    {
        w.step();
    }
    w.store
        .fail_body
        .borrow_mut()
        .push("\"done\":{\"seq\":1,".into());
    let (q, d) = w.step().unwrap();
    assert!(q.body.contains("\"finalize\""));
    assert!(matches!(d, Disposition::Retry { .. }));
    assert_eq!(
        (w.discord.posts("1").len(), w.discord.posts("2").len()),
        (1, 1)
    );
    rate_limit_posts(&w, "2");
    w.drain();
    assert_eq!(w.discord.posts("2").len(), 6);
    let embed = summary(&w);
    assert_eq!(embed["fields"][0]["value"], "1");
    give_up_kept(&w, &id, 1, "J1", &j1, "2");
}

#[test]
fn a_failed_post_after_a_crash_keeps_the_reservation() {
    // F6, 2.5: a delivery reserved job 0, posted it and died before the commit. Its
    // redelivery posts again under the same nonce, and that post fails. The job may be in the
    // channel, so its reservation stays: another request posting the same job right after
    // reports a duplicate instead of posting it a second time.
    let w = World::new();
    let j = json!({"job_title": "Env", "company_name": "Pixel Forge", "team": "art", "job_url": "https://jobs.example.com/env"});
    w.openai.push(openai_jobs(json!([j.clone()])));
    let (id, _) = w.post(&format!("image: {POSTER}"));
    while w
        .queues
        .pending
        .borrow()
        .iter()
        .any(|q| q.body.contains("\"parse\""))
    {
        w.step();
    }
    let stored: Value = serde_json::from_str(&w.store.text(&format!(
        "SELECT jobs FROM sources WHERE request_id = '{id}'"
    )))
    .unwrap();
    let keys = lookup_keys(&JobPosting::from_dict(&stored[0]));
    let finalize = {
        let mut pending = w.queues.pending.borrow_mut();
        let i = pending
            .iter()
            .position(|q| q.body.contains("\"finalize\""))
            .unwrap();
        pending.remove(i).unwrap()
    };
    // The first delivery: plan and reserve (its post went out; it died before the commit).
    let ctx = w.ctx();
    let client = StoreClient::new(&ctx.store);
    run(
        &w.clock,
        client.plan(&PlanRequest {
            rid: id.clone(),
            lease_id: finalize.id.clone(),
            max_jobs: 36,
            one_copy: false,
        }),
    )
    .unwrap();
    run(
        &w.clock,
        client.step(&StepRequest {
            rid: id.clone(),
            lease_id: finalize.id.clone(),
            reserve: Some(StepReserve {
                seq: 0,
                keys: keys.clone(),
            }),
            ..StepRequest::default()
        }),
    )
    .unwrap();
    // The redelivery's post fails.
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_json(
            400,
            json!({"message": "Invalid Form Body", "code": 50035}),
        )],
    );
    run(
        &w.clock,
        flow::consume(
            &ctx,
            ConsumerQueue::Dispatch,
            &finalize.body,
            &MessageMeta {
                id: finalize.id.clone(),
                attempts: 2,
            },
        ),
    );
    assert_eq!(w.state(&id), "closed");
    assert!(notes(&summary(&w)).contains("Failed to post `Env` to #art-jobs"));
    assert_eq!(
        w.store.int("SELECT COUNT(*) FROM history WHERE state = 0"),
        1
    );
    // Another request with the same job: a duplicate, not a second post.
    post_poster(&w, "https://cdn.example.com/other.png", json!([j]));
    assert!(w.logs.contains("🔁 Duplicate job ignored: 'Env'"));
    assert_eq!(w.discord.posts("1").len(), 1);
}
