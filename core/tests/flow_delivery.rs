//! F8 delivery (FOLLOW-1 in HTTP mode): CLI-19..21, the token window, the 3 s settle wait and
//! the webhook retry policy.

mod common;

use common::world::*;
use la_commu_core::discord_http::DiscordClient;
use la_commu_core::embeds;
use la_commu_core::flow::delivery::{deliver, Report, Target};
use la_commu_core::io::{HttpMethod, Level};
use la_commu_core::messages;
use serde_json::json;

const PATH: &str = "/webhooks/77/itok/messages/@original";

fn target(created_ms: u64) -> Target<'static> {
    Target {
        interaction_id: "1011",
        app_id: APP,
        token: "itok",
        created_ms,
    }
}

fn send(w: &World, created_ms: u64, settle: bool) -> bool {
    let client = DiscordClient::new(&w.discord, &w.clock, &w.logs, 48);
    let embed = embeds::summary_embed(&[messages::summary_line("A", "S", "1")], &[]);
    run(
        &w.clock,
        deliver(
            &client,
            &w.clock,
            &w.logs,
            target(created_ms),
            &embed,
            Report::Summary {
                posted: 1,
                issues: 0,
            },
            settle,
        ),
    )
}

#[test]
fn fallback_short_message() {
    // CLI-19: a 400 on the embed → one content-only fallback (≤ 2000), no embed.
    let w = World::new();
    w.discord.script(
        HttpMethod::Patch,
        PATH,
        vec![discord_json(
            400,
            json!({"message": "Invalid Form Body", "code": 50035}),
        )],
    );
    assert!(send(&w, START_MS, false));
    let patches = w.discord.patches();
    assert_eq!(patches.len(), 2);
    let fallback = &patches[1];
    assert_eq!(fallback["embeds"], json!([]));
    let content = fallback["content"].as_str().unwrap();
    assert_eq!(
        content,
        "📬 Job posting summary: the full response could not be displayed (Discord error 400). Check the bot logs for details."
    );
    assert!(content.chars().count() <= 2000);
    assert_eq!(fallback["allowed_mentions"], json!({"parse": []}));
    assert!(w.logs.contains("⚠️ Discord rejected the followup embed: 400 Bad Request (error code: 50035): Invalid Form Body"));
}

#[test]
fn gives_up_quietly() {
    // CLI-20: 400 then 5xx on the fallback (retried by the webhook policy) → nothing raised.
    let w = World::new();
    let mut replies = vec![discord_json(400, json!({"message": "bad", "code": 50035}))];
    replies.extend((0..5).map(|_| discord_text(500, "oops")));
    w.discord.script(HttpMethod::Patch, PATH, replies);
    assert!(!send(&w, START_MS, false));
    assert_eq!(w.discord.patches().len(), 6);
    assert_eq!(
        w.logs.at(Level::Error),
        ["🚫 Fallback followup failed too: 500 Internal Server Error (error code: 0): oops"]
    );
}

#[test]
fn expired_not_retried() {
    // CLI-21: any 404, or a 401 with code 50027, is one call and the "expired" WARNING.
    for reply in [
        discord_json(404, json!({"message": "Unknown Webhook", "code": 10015})),
        discord_text(404, "not found"),
        discord_json(
            401,
            json!({"message": "Invalid Webhook Token", "code": 50027}),
        ),
    ] {
        let w = World::new();
        w.discord.script(HttpMethod::Patch, PATH, vec![reply]);
        assert!(!send(&w, START_MS, false));
        assert_eq!(w.discord.patches().len(), 1);
        assert_eq!(
            w.logs.lines(),
            ["⚠️ Interaction expired before followup could be sent"]
        );
    }
}

#[test]
fn transient_webhook_errors_are_retried() {
    // 4.2: PATCH 503 then 200 → delivered, no fallback.
    let w = World::new();
    w.discord
        .script(HttpMethod::Patch, PATH, vec![discord_text(503, "busy")]);
    assert!(send(&w, START_MS, false));
    assert_eq!(w.discord.patches().len(), 2);
    assert!(w.discord.patches()[1]["embeds"][0]["title"] == "📬 Job posting summary");
    assert_eq!(w.clock.slept(), [1_000]);
}

#[test]
fn no_call_after_the_token_window() {
    // F8 step 2: nothing is sent at or after T0 + 15 min − 10 s; the result is logged.
    let w = World::new();
    w.clock.advance(15 * 60_000 - 10_000);
    assert!(!send(&w, START_MS, true));
    assert!(w.discord.requests.borrow().is_empty());
    assert_eq!(
        w.logs.lines(),
        [
            "⚠️ Interaction expired before followup could be sent",
            "🧾 Summary for interaction 1011 not delivered: posted=1 issues=0"
        ]
    );
}

#[test]
fn waits_for_the_deferred_response() {
    // F8 step 1: a result ready before T0 + 3 s waits.
    let w = World::new();
    w.clock.advance(1_000);
    assert!(send(&w, START_MS, true));
    assert_eq!(w.clock.slept(), [2_000]);
    let w = World::new();
    w.clock.advance(1_000);
    assert!(send(&w, START_MS, false));
    assert!(w.clock.slept().is_empty());
}

#[test]
fn long_webhook_rate_limit_takes_the_fallback() {
    // 4.2: a 429 over 10 s is not slept on a webhook; the fallback is tried.
    let w = World::new();
    w.discord.script(
        HttpMethod::Patch,
        PATH,
        vec![discord_json(
            429,
            json!({"message": "You are being rate limited.", "retry_after": 25.0}),
        )],
    );
    assert!(send(&w, START_MS, false));
    let patches = w.discord.patches();
    assert_eq!(patches.len(), 2);
    assert!(patches[1]["content"]
        .as_str()
        .unwrap()
        .contains("(Discord error 429)"));
}
