//! The Discord REST client (design 4): discord.py 2.6.3's retry policies for bot and webhook
//! routes, pacing, the budget and the breakers, over the fake transport and virtual time.

mod common;

use common::world::*;
use la_commu_core::discord_http::{Call, DiscordClient, DiscordError};
use la_commu_core::io::{DiscordHttpResponse, HttpMethod, Level, TransportError};
use serde_json::json;

fn client(w: &World, budget: u32) -> DiscordClient<'_, FakeDiscord, Clock, Logs> {
    DiscordClient::new(&w.discord, &w.clock, &w.logs, budget)
}

fn post(
    w: &World,
    c: &DiscordClient<'_, FakeDiscord, Clock, Logs>,
    channel: &str,
) -> Result<u16, DiscordError> {
    run(
        &w.clock,
        c.post_message(channel, "{\"nonce\":\"lc1-0\"}".into()),
    )
    .map(|s| s.status)
}

#[test]
fn bot_route_retries_listed_5xx_only() {
    let w = World::new();
    let c = client(&w, 48);
    // 502, 502, 200 → one success after sleeps of 1 s and 3 s.
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_text(502, "x"), discord_text(502, "x")],
    );
    assert_eq!(post(&w, &c, "1"), Ok(200));
    assert_eq!(w.clock.slept(), [1_000, 3_000]);
    // 503 is not in {500, 502, 504, 524}: an error at once.
    w.discord.script(
        HttpMethod::Post,
        "/channels/2/messages",
        vec![discord_text(503, "busy")],
    );
    let e = post(&w, &c, "2").unwrap_err();
    assert_eq!(
        e.to_string(),
        "503 Service Unavailable (error code: 0): busy"
    );
    assert_eq!(
        w.discord
            .calls(HttpMethod::Post, "/channels/2/messages")
            .len(),
        1
    );
    // Exhausted retries on 524: the last response is the error.
    w.discord.script(
        HttpMethod::Get,
        "/channels/9",
        (0..5).map(|_| discord_text(524, "timeout")).collect(),
    );
    let e = run(&w.clock, c.get_channel("9")).unwrap_err();
    assert_eq!(e.status(), Some(524));
    assert_eq!(w.discord.calls(HttpMethod::Get, "/channels/9").len(), 5);
    assert_eq!(c.remaining_budget(), 48 - 3 - 1 - 5);
}

#[test]
fn json_429_with_via_is_slept_then_retried() {
    let w = World::new();
    let c = client(&w, 48);
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_json(
            429,
            json!({"message": "You are being rate limited.", "retry_after": 1.5, "global": false}),
        )],
    );
    assert_eq!(post(&w, &c, "1"), Ok(200));
    assert_eq!(w.clock.slept(), [1_500]);
    // Over 10 s: not slept; the caller continues later.
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_json(
            429,
            json!({"message": "You are being rate limited.", "retry_after": 12.5}),
        )],
    );
    match post(&w, &c, "1") {
        Err(DiscordError::RateLimited { retry_after_s, .. }) => assert_eq!(retry_after_s, 12.5),
        other => panic!("{other:?}"),
    }
    assert!(c.dispatch_breaker().is_none());
}

#[test]
fn cloudflare_429_opens_the_dispatch_breaker() {
    // A non-JSON 429, or one without Via: no retry, and no more bot-route calls.
    let w = World::new();
    let c = client(&w, 48);
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_text(429, "error code: 1015")],
    );
    let e = post(&w, &c, "1").unwrap_err();
    assert_eq!(
        e.to_string(),
        "429 Too Many Requests (error code: 0): error code: 1015"
    );
    assert!(w
        .logs
        .at(Level::Error)
        .contains(&"🔌 Discord refused the bot (429); no more calls in this dispatch".to_string()));
    let calls = w.discord.requests.borrow().len();
    assert_eq!(post(&w, &c, "2").unwrap_err(), e);
    assert_eq!(run(&w.clock, c.get_channel("2")).unwrap_err(), e);
    assert_eq!(w.discord.requests.borrow().len(), calls);
    // A JSON 429 without Via is a Cloudflare ban too.
    let w = World::new();
    let c = client(&w, 48);
    let mut no_via =
        discord_json(429, json!({"message": "slow down", "retry_after": 1.0})).unwrap();
    no_via.via = None;
    w.discord
        .script(HttpMethod::Get, "/channels/1", vec![Ok(no_via)]);
    assert!(run(&w.clock, c.get_channel("1")).is_err());
    assert!(c.dispatch_breaker().is_some());
    // Webhook routes are not cut off by the bot breaker.
    assert!(run(&w.clock, c.edit_original(APP, "itok", "{}".into())).is_ok());
}

#[test]
fn unauthorized_opens_the_dispatch_breaker() {
    let w = World::new();
    let c = client(&w, 48);
    w.discord.script(
        HttpMethod::Get,
        "/channels/1",
        vec![discord_json(
            401,
            json!({"message": "401: Unauthorized", "code": 0}),
        )],
    );
    let e = run(&w.clock, c.get_channel("1")).unwrap_err();
    assert_eq!(
        e.to_string(),
        "401 Unauthorized (error code: 0): 401: Unauthorized"
    );
    assert_eq!(post(&w, &c, "2").unwrap_err(), e);
    assert_eq!(w.discord.requests.borrow().len(), 1);
}

#[test]
fn channel_breaker_on_403_and_404() {
    let w = World::new();
    let c = client(&w, 48);
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_json(
            403,
            json!({"message": "Missing Permissions", "code": 50013}),
        )],
    );
    let e = post(&w, &c, "1").unwrap_err();
    assert_eq!(
        e.to_string(),
        "403 Forbidden (error code: 50013): Missing Permissions"
    );
    assert_eq!(post(&w, &c, "1").unwrap_err(), e);
    assert_eq!(
        w.discord
            .calls(HttpMethod::Post, "/channels/1/messages")
            .len(),
        1
    );
    // Other channels are unaffected.
    assert_eq!(post(&w, &c, "2"), Ok(200));
}

#[test]
fn connection_errors_are_retried() {
    let w = World::new();
    let c = client(&w, 48);
    w.discord.script(
        HttpMethod::Patch,
        "/webhooks/",
        vec![
            Err(TransportError::connection("connection reset")),
            Err(TransportError::timeout("timed out")),
        ],
    );
    assert!(run(&w.clock, c.edit_original(APP, "itok", "{}".into())).is_ok());
    assert_eq!(w.clock.slept(), [1_000, 3_000]);
    // After the last attempt, the transport error is returned.
    let w = World::new();
    let c = client(&w, 48);
    w.discord.script(
        HttpMethod::Get,
        "/channels/1",
        (0..5)
            .map(|_| Err(TransportError::timeout("timed out after 10000 ms")))
            .collect(),
    );
    let e = run(&w.clock, c.get_channel("1")).unwrap_err();
    assert_eq!(
        e.to_string(),
        "Discord request failed: timed out after 10000 ms"
    );
    assert_eq!(e.status_text(), "timeout");
}

#[test]
fn webhook_retries_any_5xx() {
    let w = World::new();
    let c = client(&w, 48);
    w.discord.script(
        HttpMethod::Patch,
        "/webhooks/",
        vec![discord_text(503, "x"), discord_text(501, "y")],
    );
    assert!(run(&w.clock, c.edit_original(APP, "itok", "{}".into())).is_ok());
    assert_eq!(w.discord.patches().len(), 3);
    // A webhook 429 without Via is an error at once.
    let mut no_via = discord_json(429, json!({"retry_after": 1.0})).unwrap();
    no_via.via = None;
    w.discord
        .script(HttpMethod::Patch, "/webhooks/", vec![Ok(no_via)]);
    assert!(run(&w.clock, c.edit_original(APP, "itok", "{}".into())).is_err());
    assert!(c.dispatch_breaker().is_none());
}

#[test]
fn pacing_waits_for_the_bucket_reset() {
    let w = World::new();
    let c = client(&w, 48);
    let paced = DiscordHttpResponse {
        status: 200,
        content_type: Some("application/json".into()),
        body: "{}".into(),
        ratelimit_remaining: Some("0".into()),
        ratelimit_reset_after: Some("2.5".into()),
        ..DiscordHttpResponse::default()
    };
    w.discord
        .script(HttpMethod::Post, "/channels/1/messages", vec![Ok(paced)]);
    assert_eq!(post(&w, &c, "1"), Ok(200));
    assert!(w.clock.slept().is_empty());
    assert_eq!(post(&w, &c, "1"), Ok(200));
    assert_eq!(w.clock.slept(), [2_500]);
    // Another bucket is not paced.
    assert_eq!(post(&w, &c, "2"), Ok(200));
    assert_eq!(w.clock.slept(), [2_500]);
}

#[test]
fn budget_is_enforced_per_attempt() {
    let w = World::new();
    let c = client(&w, 2);
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        vec![discord_text(502, "x"), discord_text(502, "x")],
    );
    assert_eq!(post(&w, &c, "1"), Err(DiscordError::Budget));
    assert_eq!(w.discord.requests.borrow().len(), 2);
    assert_eq!(c.remaining_budget(), 0);
    assert_eq!(run(&w.clock, c.get_channel("1")), Err(DiscordError::Budget));
}

#[test]
fn single_attempt_calls() {
    // F2: one attempt, its own timeout.
    let w = World::new();
    let c = client(&w, 1);
    w.discord.script(
        HttpMethod::Get,
        "/guilds/123/channels",
        vec![discord_text(500, "x")],
    );
    let call = Call {
        max_attempts: 1,
        timeout_ms: 1_500,
        ..Call::bot(HttpMethod::Get, "/guilds/123/channels".into(), None)
    };
    assert!(run(&w.clock, c.request(&call)).is_err());
    assert_eq!(w.discord.requests.borrow().len(), 1);
    assert_eq!(w.discord.requests.borrow()[0].timeout_ms, 1_500);
    assert!(w.clock.slept().is_empty());
}
