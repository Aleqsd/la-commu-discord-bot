//! OpenAI calls (design 6.2, spec §8.1, §8.5-8.6): the SDK's single retry, `x-should-retry`,
//! `retry-after`, the error names and the size guard (OAI-14, 15, 16, 18, 21).

mod common;

use common::world::*;
use la_commu_core::io::{OpenAiHttpResponse, TransportError};
use la_commu_core::openai::{call, OpenAiFailure};
use serde_json::json;

fn go(w: &World) -> Result<String, OpenAiFailure> {
    run(
        &w.clock,
        call(
            &w.openai,
            &w.clock,
            &w.logs,
            "https://api.openai.com/v1/responses",
            "{}".into(),
            12_500,
        ),
    )
}

fn failed(error_type: &str, retryable: bool) -> Result<String, OpenAiFailure> {
    Err(OpenAiFailure::Failed {
        error_type: error_type.into(),
        retryable,
    })
}

#[test]
fn sdk_retry_policy() {
    // OAI-14: at most 2 attempts, the configured timeout on each.
    let w = World::new();
    w.openai.push(openai_status(500));
    w.openai.push(openai_ok("{\"jobs\": []}"));
    assert_eq!(go(&w), Ok("{\"jobs\": []}".into()));
    assert_eq!(w.openai.requests.borrow().len(), 2);
    assert!(w
        .openai
        .requests
        .borrow()
        .iter()
        .all(|r| r.timeout_ms == 12_500));
    let slept = w.clock.slept();
    assert_eq!(slept.len(), 1);
    assert!((375..=500).contains(&slept[0]), "{slept:?}");
    // Two failures: the error after the second attempt.
    let w = World::new();
    w.openai.push(openai_status(500));
    w.openai.push(openai_status(502));
    assert_eq!(go(&w), failed("InternalServerError", true));
    assert_eq!(w.openai.requests.borrow().len(), 2);
    // `x-should-retry: false` is never retried; `true` retries a 400.
    let w = World::new();
    let mut r = openai_status(500).unwrap();
    r.x_should_retry = Some("false".into());
    w.openai.push(Ok(r));
    assert_eq!(go(&w), failed("InternalServerError", true));
    assert_eq!(w.openai.requests.borrow().len(), 1);
    let w = World::new();
    let mut r = openai_status(400).unwrap();
    r.x_should_retry = Some("true".into());
    w.openai.push(Ok(r));
    w.openai.push(openai_ok("x"));
    assert!(go(&w).is_ok());
    // `retry-after` within (0, 60] is honoured.
    let w = World::new();
    let mut r = openai_status(429).unwrap();
    r.retry_after = Some("7".into());
    w.openai.push(Ok(r));
    w.openai.push(openai_ok("x"));
    assert!(go(&w).is_ok());
    assert_eq!(w.clock.slept(), [7_000]);
}

#[test]
fn error_classification() {
    // OAI-15, OAI-18: names and retryability after the SDK retry.
    let cases: Vec<(Vec<OpenAiReply>, &str, bool)> = vec![
        (
            vec![
                Err(TransportError::connection("reset")),
                Err(TransportError::connection("reset")),
            ],
            "APIConnectionError",
            true,
        ),
        (
            vec![
                Err(TransportError::timeout("t")),
                Err(TransportError::timeout("t")),
            ],
            "APITimeoutError",
            true,
        ),
        (
            vec![openai_status(429), openai_status(429)],
            "RateLimitError",
            true,
        ),
        (
            vec![openai_status(500), openai_status(500)],
            "InternalServerError",
            true,
        ),
        (
            vec![openai_status(503), openai_status(503)],
            "InternalServerError",
            true,
        ),
        (vec![openai_status(400)], "BadRequestError", false),
        (vec![openai_status(401)], "AuthenticationError", false),
        (vec![openai_status(403)], "PermissionDeniedError", false),
        (vec![openai_status(404)], "NotFoundError", false),
        (
            vec![openai_status(409), openai_status(409)],
            "ConflictError",
            false,
        ),
        (vec![openai_status(422)], "UnprocessableEntityError", false),
        (
            vec![openai_status(408), openai_status(408)],
            "APIStatusError",
            false,
        ),
    ];
    for (replies, name, retryable) in cases {
        let w = World::new();
        for r in replies {
            w.openai.push(r);
        }
        assert_eq!(go(&w), failed(name, retryable), "{name}");
        let bool_text = if retryable { "True" } else { "False" };
        assert!(w.logs.lines().iter().any(|l| l.starts_with(&format!(
            "🚫 OpenAI request failed ({name}, retryable={bool_text}): "
        ))));
    }
    let w = World::new();
    w.openai.push(Err(TransportError::timeout("t")));
    w.openai.push(Err(TransportError::timeout("t")));
    go(&w).unwrap_err();
    assert!(w.logs.contains(
        "🚫 OpenAI request failed (APITimeoutError, retryable=True): Request timed out."
    ));
}

#[test]
fn unusual_success_bodies_and_the_size_guard() {
    // P8: JSONDecodeError; non-JSON content types; the 8 MB guard (ValueError).
    let w = World::new();
    w.openai.push(Ok(OpenAiHttpResponse {
        status: 200,
        content_type: Some("application/json".into()),
        body: b"not json".to_vec(),
        ..OpenAiHttpResponse::default()
    }));
    assert_eq!(go(&w), failed("JSONDecodeError", false));
    let w = World::new();
    w.openai.push(Ok(OpenAiHttpResponse {
        status: 200,
        content_type: Some("text/plain".into()),
        body: b"plain text".to_vec(),
        ..OpenAiHttpResponse::default()
    }));
    assert_eq!(go(&w), Ok(String::new()));
    assert!(w.logs.contains("🤖 OpenAI responded with 0 characters"));
    let w = World::new();
    w.openai.push(Ok(OpenAiHttpResponse {
        status: 200,
        body_too_large: true,
        ..OpenAiHttpResponse::default()
    }));
    assert_eq!(go(&w), failed("ValueError", false));
    // OAI-16 and OAI-21 through `call`.
    let w = World::new();
    w.openai.push(openai_raw(
        200,
        json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}}),
    ));
    assert_eq!(
        go(&w),
        Err(OpenAiFailure::Truncated("max_output_tokens".into()))
    );
    let w = World::new();
    w.openai
        .push(openai_raw(200, json!({"status": "incomplete"})));
    assert_eq!(go(&w), Err(OpenAiFailure::Truncated("incomplete".into())));
    let w = World::new();
    w.openai.push(openai_raw(
        200,
        json!({"status": "failed", "error": {"code": "server_error", "message": "m"}}),
    ));
    assert_eq!(go(&w), failed("ResponseFailed", true));
    let w = World::new();
    w.openai
        .push(openai_raw(200, json!({"status": "cancelled"})));
    assert_eq!(go(&w), failed("ResponseCancelled", false));
    assert!(w.logs.contains("🚫 OpenAI response cancelled: cancelled"));
}
