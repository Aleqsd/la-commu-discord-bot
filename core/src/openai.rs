//! OpenAI calls (spec §8.5-8.7, design 6.2): the openai-python 2.30.0 retry policy (one retry),
//! the error names shown to users, the Responses API body handling and `_extract_jobs`.

use serde_json::{Map, Value};

use crate::io::{
    Level, Logger, OpenAiHttpRequest, OpenAiHttpResponse, OpenAiTransport, Timer,
    TransportErrorKind,
};
use crate::jobs::{py_str, JobObject};
use crate::{httpdate, pystr};

/// The response body size guard (design 6.2).
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Attempts per call: the SDK's `max_retries=1`.
pub const MAX_ATTEMPTS: u32 = 2;
/// `_extract_jobs` stops after this many top-level structures (P8, design 8.4).
pub const MAX_CANDIDATES: usize = 200;

/// The keys that make an object without `"jobs"` a job (`JOB_KEYS`).
pub const JOB_KEYS: [&str; 14] = [
    "job_title",
    "company_name",
    "job_url",
    "source_url",
    "location",
    "work_model",
    "seniority",
    "contract_type",
    "remote_friendly",
    "compensation",
    "description_summary",
    "skills",
    "team",
    "known_titles",
];

/// Why a call produced no usable output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenAiFailure {
    /// `status: incomplete` (`OpenAITruncatedError`, never retryable): the reason.
    Truncated(String),
    /// `OpenAIRequestError`: the exception class name shown to users, and whether a retry may help.
    Failed { error_type: String, retryable: bool },
}

/// One failed attempt, before the SDK decides whether to retry.
struct AttemptError {
    error_type: &'static str,
    message: String,
    /// The SDK retries this attempt (`_should_retry`, connection errors, timeouts).
    sdk_retry: bool,
    /// Retryable at the bot level (`_is_retryable`).
    retryable: bool,
    /// Headers for `_calculate_retry_timeout`.
    response: Option<OpenAiHttpResponse>,
}

/// The exception class of an error status (`_make_status_error`).
pub fn status_error_type(status: u16) -> &'static str {
    match status {
        400 => "BadRequestError",
        401 => "AuthenticationError",
        403 => "PermissionDeniedError",
        404 => "NotFoundError",
        409 => "ConflictError",
        422 => "UnprocessableEntityError",
        429 => "RateLimitError",
        s if s >= 500 => "InternalServerError",
        _ => "APIStatusError",
    }
}

/// `_is_retryable` for a status error: 429 and every status ≥ 500.
pub fn status_is_retryable(status: u16) -> bool {
    status == 429 || status >= 500
}

/// `_should_retry(response)`: `x-should-retry` first, then 408, 409, 429 and ≥ 500.
pub fn should_retry(response: &OpenAiHttpResponse) -> bool {
    match response.x_should_retry.as_deref() {
        Some("true") => return true,
        Some("false") => return false,
        _ => {}
    }
    matches!(response.status, 408 | 409 | 429) || response.status >= 500
}

/// `_parse_retry_after_header`: `retry-after-ms`, then `retry-after` in seconds or as an HTTP
/// date (relative to `now_ms`).
pub fn retry_after_s(response: &OpenAiHttpResponse, now_ms: u64) -> Option<f64> {
    if let Some(ms) = response
        .retry_after_ms
        .as_deref()
        .and_then(|v| crate::config::py_float(v).ok())
    {
        return Some(ms / 1000.0);
    }
    let header = response.retry_after.as_deref()?;
    if let Ok(s) = crate::config::py_float(header) {
        return Some(s);
    }
    let date = httpdate::parse(header)?;
    Some(date as f64 - now_ms as f64 / 1000.0)
}

/// `_calculate_retry_timeout` for the single retry: the server's delay when `0 < value ≤ 60`,
/// else 0.5 s × `jitter` (in `[0.75, 1]`).
pub fn retry_delay_ms(response: Option<&OpenAiHttpResponse>, now_ms: u64, jitter: f64) -> u64 {
    if let Some(s) = response.and_then(|r| retry_after_s(r, now_ms)) {
        if s > 0.0 && s <= 60.0 {
            return (s * 1000.0).round() as u64;
        }
    }
    let seconds = (0.5 * jitter).max(0.0);
    (seconds * 1000.0).round() as u64
}

/// A deterministic jitter in `[0.75, 1]` from the clock (the SDK uses `random()`).
pub fn jitter_from(now_ms: u64) -> f64 {
    1.0 - 0.25 * ((now_ms % 1000) as f64 / 1000.0)
}

/// The message of `APIStatusError` (`_make_status_error_from_response`).
fn status_message(response: &OpenAiHttpResponse) -> String {
    let text = String::from_utf8_lossy(&response.body);
    let text = pystr::strip(&text);
    // Python prints the decoded body (a dict keeps its key order).
    match serde_json::from_str::<crate::discord_http::OJson>(text) {
        Ok(body) => format!("Error code: {} - {}", response.status, body.py_str()),
        Err(_) if !text.is_empty() => text.to_string(),
        Err(_) => format!("Error code: {}", response.status),
    }
}

fn python_bool(b: bool) -> &'static str {
    if b {
        "True"
    } else {
        "False"
    }
}

/// The text of a 2xx body (`Response.output_text`, or the SDK's raw-text fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// The output text (`""` when the body is not a Response).
    Text(String),
    /// `status: incomplete`: the reason, and the `details` text for the log.
    Incomplete { reason: String, details: String },
    /// `status: failed` or `cancelled`.
    Failed {
        status: String,
        error: String,
        retryable: bool,
    },
}

fn py_repr_text(s: &str) -> String {
    crate::jobs::py_repr(&Value::String(s.to_string()))
}

/// Interprets a 2xx Responses body (P8): a content type ending in `json` must parse
/// (`JSONDecodeError` otherwise); any other content type is parsed when possible and otherwise
/// read as a response without `status` and with an empty text.
pub fn parse_success(content_type: Option<&str>, body: &[u8]) -> Result<Parsed, (String, String)> {
    let ct = content_type.unwrap_or("*");
    let media = ct.split(';').next().unwrap_or("");
    let data: Value = if media.ends_with("json") {
        serde_json::from_slice(body).map_err(|e| ("JSONDecodeError".to_string(), e.to_string()))?
    } else {
        match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => return Ok(Parsed::Text(String::new())),
        }
    };
    let Value::Object(map) = data else {
        return Ok(Parsed::Text(String::new()));
    };
    match map.get("status").and_then(Value::as_str) {
        Some("incomplete") => {
            let reason = map
                .get("incomplete_details")
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty());
            let details = match map.get("incomplete_details") {
                Some(Value::Object(d)) => match d.get("reason") {
                    Some(Value::String(r)) => format!("reason={}", py_repr_text(r)),
                    _ => "reason=None".to_string(),
                },
                _ => "None".to_string(),
            };
            Ok(Parsed::Incomplete {
                reason: reason.unwrap_or("incomplete").to_string(),
                details,
            })
        }
        Some(status @ ("failed" | "cancelled")) => {
            let error = map.get("error");
            let code = error.and_then(|e| e.get("code")).and_then(Value::as_str);
            let text = match error {
                Some(Value::Object(e)) => {
                    let field = |k: &str| match e.get(k) {
                        Some(Value::String(s)) => py_repr_text(s),
                        Some(Value::Null) | None => "None".to_string(),
                        Some(other) => py_str(other),
                    };
                    format!("code={} message={}", field("code"), field("message"))
                }
                _ => status.to_string(),
            };
            Ok(Parsed::Failed {
                status: status.to_string(),
                error: text,
                retryable: matches!(code, Some("server_error" | "rate_limit_exceeded")),
            })
        }
        _ => Ok(Parsed::Text(output_text(&map))),
    }
}

/// `Response.output_text`: the `output_text` parts of the `message` items, concatenated
/// (`refusal` parts are ignored).
pub fn output_text(response: &Map<String, Value>) -> String {
    let mut out = String::new();
    let Some(Value::Array(items)) = response.get("output") else {
        return out;
    };
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(Value::Array(parts)) = item.get("content") else {
            continue;
        };
        for part in parts {
            if part.get("type").and_then(Value::as_str) == Some("output_text") {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    out.push_str(text);
                }
            }
        }
    }
    out
}

/// Turns a 2xx body into the output text, logging as `_call_openai` does.
pub fn finish_success<L: Logger>(
    log: &L,
    content_type: Option<&str>,
    body: &[u8],
) -> Result<String, OpenAiFailure> {
    match parse_success(content_type, body) {
        Err((error_type, message)) => {
            log.error(&format!(
                "🚫 OpenAI request failed ({error_type}, retryable=False): {message}"
            ));
            Err(OpenAiFailure::Failed {
                error_type,
                retryable: false,
            })
        }
        Ok(Parsed::Incomplete { reason, details }) => {
            log.warn(&format!(
                "⚠️ OpenAI response incomplete, discarding it: {details}"
            ));
            Err(OpenAiFailure::Truncated(reason))
        }
        Ok(Parsed::Failed {
            status,
            error,
            retryable,
        }) => {
            log.error(&format!("🚫 OpenAI response {status}: {error}"));
            let mut name = String::from("Response");
            let mut chars = status.chars();
            if let Some(first) = chars.next() {
                name.extend(first.to_uppercase());
                name.push_str(chars.as_str());
            }
            Err(OpenAiFailure::Failed {
                error_type: name,
                retryable,
            })
        }
        Ok(Parsed::Text(text)) => {
            log.info(&format!(
                "🤖 OpenAI responded with {} characters",
                pystr::char_len(&text)
            ));
            Ok(text)
        }
    }
}

/// One Responses API call with the SDK's single retry. `timeout_ms` is per attempt.
pub async fn call<T, Tm, L>(
    transport: &T,
    timer: &Tm,
    log: &L,
    url: &str,
    body: String,
    timeout_ms: u64,
) -> Result<String, OpenAiFailure>
where
    T: OpenAiTransport,
    Tm: Timer,
    L: Logger,
{
    let request = OpenAiHttpRequest {
        url: url.to_string(),
        body,
        timeout_ms,
    };
    let mut attempt = 0;
    loop {
        attempt += 1;
        let error = match transport.send(&request).await {
            Err(e) => {
                let (error_type, message) = match e.kind {
                    TransportErrorKind::Timeout => ("APITimeoutError", "Request timed out."),
                    _ => ("APIConnectionError", "Connection error."),
                };
                AttemptError {
                    error_type,
                    message: message.to_string(),
                    sdk_retry: true,
                    retryable: true,
                    response: None,
                }
            }
            Ok(response) if (200..300).contains(&response.status) => {
                if response.body_too_large || response.body.len() > MAX_RESPONSE_BYTES {
                    log.error(&format!(
                        "🚫 OpenAI request failed (ValueError, retryable=False): response body is larger than {MAX_RESPONSE_BYTES} bytes"
                    ));
                    return Err(OpenAiFailure::Failed {
                        error_type: "ValueError".to_string(),
                        retryable: false,
                    });
                }
                return finish_success(log, response.content_type.as_deref(), &response.body);
            }
            Ok(response) => AttemptError {
                error_type: status_error_type(response.status),
                message: status_message(&response),
                sdk_retry: should_retry(&response),
                retryable: status_is_retryable(response.status),
                response: Some(response),
            },
        };
        if error.sdk_retry && attempt < MAX_ATTEMPTS {
            let now = timer.now_ms();
            let delay = retry_delay_ms(error.response.as_ref(), now, jitter_from(now));
            timer.sleep(delay).await;
            continue;
        }
        log.error(&format!(
            "🚫 OpenAI request failed ({}, retryable={}): {}",
            error.error_type,
            python_bool(error.retryable),
            error.message
        ));
        return Err(OpenAiFailure::Failed {
            error_type: error.error_type.to_string(),
            retryable: error.retryable,
        });
    }
}

/// The canned 3-job answer used by `openai: "canned"` probes and the warm-up (no cost).
pub const CANNED_OUTPUT: &str = r#"{"jobs": [{"job_title": "Senior Environment Artist", "company_name": "Pixel Forge", "job_url": "https://studio.example.com/careers/senior-environment-artist", "location": "Lyon, France", "work_model": "Hybrid", "seniority": "Senior", "contract_type": "Full-time", "remote_friendly": true, "compensation": "55-65k EUR", "description_summary": "Build stylised open-world environments in Unreal Engine 5.", "skills": ["Unreal Engine 5", "Substance", "World building"], "team": "art", "known_titles": ["Skybound Saga"]}, {"job_title": "Gameplay Programmer", "company_name": "Pixel Forge", "job_url": "https://jobs.lever.co/pixelforge/gameplay-programmer", "location": "Remote", "work_model": "Remote", "seniority": "Mid", "contract_type": "Full-time", "remote_friendly": true, "description_summary": "Own combat and traversal systems.", "skills": ["C++", "Gameplay Ability System"], "team": "dev"}, {"job_title": "Level Designer", "company_name": "Pixel Forge", "location": "Paris", "work_model": "Onsite", "seniority": "Junior", "contract_type": "Internship", "remote_friendly": false, "skills": "Blockout, Scripting", "team": "Level Design"}]}"#;

/// The canned answer as a Responses API body.
pub fn canned_response_body() -> String {
    let body = serde_json::json!({
        "id": "resp_canned",
        "object": "response",
        "status": "completed",
        "output": [
            {"type": "reasoning", "summary": []},
            {"type": "message", "role": "assistant", "content": [
                {"type": "output_text", "text": CANNED_OUTPUT, "annotations": []}
            ]}
        ]
    });
    serde_json::to_string(&body).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// _extract_jobs (spec §8.7)
// ---------------------------------------------------------------------------------------------

/// What a decoded payload holds (`_jobs_from_payload`).
enum Payload {
    NotJobs,
    Jobs(Vec<JobObject>),
}

fn jobs_from_payload(data: &Value) -> Payload {
    match data {
        Value::Object(map) => {
            if let Some(jobs) = map.get("jobs") {
                return match jobs {
                    Value::Object(job) => Payload::Jobs(vec![job.clone()]),
                    Value::Array(items) => Payload::Jobs(
                        items
                            .iter()
                            .filter_map(|i| i.as_object().cloned())
                            .collect(),
                    ),
                    _ => Payload::NotJobs,
                };
            }
            if JOB_KEYS.iter().any(|k| map.contains_key(*k)) {
                Payload::Jobs(vec![map.clone()])
            } else {
                Payload::NotJobs
            }
        }
        Value::Array(items) => {
            let jobs: Vec<JobObject> = items
                .iter()
                .filter_map(|i| i.as_object().cloned())
                .collect();
            if !items.is_empty() && jobs.is_empty() {
                Payload::NotJobs
            } else {
                Payload::Jobs(jobs)
            }
        }
        _ => Payload::NotJobs,
    }
}

/// `_top_level_starts`: byte offsets of every `[` or `{` outside other brackets (JSON strings
/// are tracked inside brackets only; stray prose quotes do not matter).
pub fn top_level_starts(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    for (i, b) in text.bytes().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else if b == b'[' || b == b'{' {
            if depth == 0 {
                out.push(i);
            }
            depth += 1;
        } else if b == b']' || b == b'}' {
            depth = depth.saturating_sub(1);
        } else if b == b'"' && depth > 0 {
            in_string = true;
        }
    }
    out
}

/// The jobs found in a model answer, and the log line `_extract_jobs` writes when it finds none.
#[derive(Debug, Clone, PartialEq)]
pub struct Extraction {
    pub jobs: Vec<JobObject>,
    pub log: Option<(Level, String)>,
}

/// `_extract_jobs(text)`: the whole text as JSON, else each top-level structure in order; the
/// first non-empty job list wins.
pub fn extract_jobs(text: &str) -> Extraction {
    if text.is_empty() {
        return Extraction {
            jobs: Vec::new(),
            log: None,
        };
    }
    let mut text = pystr::strip(text).to_string();
    if text.starts_with("```") {
        let kept: Vec<&str> = pystr::splitlines(&text)
            .filter(|line| !pystr::strip(line).starts_with("```"))
            .collect();
        text = pystr::strip(&kept.join("\n")).to_string();
    }
    let mut first_value: Option<Value> = None;
    let mut reported_empty = false;
    let mut consider = |value: Value, first: &mut Option<Value>| -> Option<Vec<JobObject>> {
        let payload = jobs_from_payload(&value);
        if first.is_none() {
            *first = Some(value);
        }
        match payload {
            Payload::NotJobs => None,
            Payload::Jobs(jobs) if !jobs.is_empty() => Some(jobs),
            Payload::Jobs(_) => {
                reported_empty = true;
                None
            }
        }
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => {
            if let Some(jobs) = consider(value, &mut first_value) {
                return Extraction { jobs, log: None };
            }
        }
        Err(_) => {
            for start in top_level_starts(&text).into_iter().take(MAX_CANDIDATES) {
                let Some(rest) = text.get(start..) else {
                    continue;
                };
                let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
                if let Some(Ok(value)) = stream.next() {
                    if let Some(jobs) = consider(value, &mut first_value) {
                        return Extraction { jobs, log: None };
                    }
                }
            }
        }
    }
    let preview = pystr::prefix_chars(&text, 200).replace('\n', " ");
    let log = if reported_empty {
        (
            Level::Info,
            "📭 OpenAI reported no job postings".to_string(),
        )
    } else {
        match first_value {
            None => (
                Level::Warning,
                format!("⚠️ No JSON payload detected in OpenAI response (preview: {preview}...)"),
            ),
            Some(Value::Array(_)) => (
                Level::Warning,
                format!("⚠️ JSON array contained no dict objects (preview: {preview}...)"),
            ),
            Some(_) => (
                Level::Warning,
                format!("⚠️ OpenAI JSON did not contain job objects (preview: {preview}...)"),
            ),
        }
    };
    Extraction {
        jobs: Vec::new(),
        log: Some(log),
    }
}

/// The SDK's retry schedule as the bot sees it (CLI-25): a retryable failure of try `n` of a
/// `post` is retried with the delay of the next try (60 s after try 1, 180 s after try 2).
pub fn retry_delay_s(try_n: u8) -> Option<u32> {
    match try_n {
        1 => Some(60),
        2 => Some(180),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn resp(status: u16) -> OpenAiHttpResponse {
        OpenAiHttpResponse {
            status,
            ..OpenAiHttpResponse::default()
        }
    }

    #[test]
    fn error_classification() {
        // OAI-15, 18, 21 (status part).
        for (status, name, retryable) in [
            (400, "BadRequestError", false),
            (401, "AuthenticationError", false),
            (403, "PermissionDeniedError", false),
            (404, "NotFoundError", false),
            (408, "APIStatusError", false),
            (409, "ConflictError", false),
            (422, "UnprocessableEntityError", false),
            (429, "RateLimitError", true),
            (500, "InternalServerError", true),
            (503, "InternalServerError", true),
            (418, "APIStatusError", false),
        ] {
            assert_eq!(status_error_type(status), name);
            assert_eq!(status_is_retryable(status), retryable, "{status}");
        }
        assert!(should_retry(&resp(408)));
        assert!(should_retry(&resp(409)));
        assert!(!should_retry(&resp(400)));
        let mut r = resp(400);
        r.x_should_retry = Some("true".into());
        assert!(should_retry(&r));
        let mut r = resp(500);
        r.x_should_retry = Some("false".into());
        assert!(!should_retry(&r));
    }

    #[test]
    fn retry_after_headers() {
        let mut r = resp(429);
        r.retry_after_ms = Some("1500".into());
        assert_eq!(retry_delay_ms(Some(&r), 0, 1.0), 1500);
        let mut r = resp(429);
        r.retry_after = Some("2".into());
        assert_eq!(retry_delay_ms(Some(&r), 0, 1.0), 2000);
        r.retry_after = Some("61".into());
        assert_eq!(retry_delay_ms(Some(&r), 0, 1.0), 500);
        r.retry_after = Some("Sun, 06 Nov 1994 08:49:40 GMT".into());
        assert_eq!(retry_delay_ms(Some(&r), 784_111_777_000, 1.0), 3000);
        assert_eq!(retry_delay_ms(None, 0, 0.75), 375);
        assert!((0.75..=1.0).contains(&jitter_from(999)));
    }

    #[test]
    fn unusual_success_bodies() {
        // P8: JSON content type with a bad body; other content types.
        assert_eq!(
            parse_success(Some("application/json"), b"oops")
                .unwrap_err()
                .0,
            "JSONDecodeError"
        );
        assert_eq!(
            parse_success(Some("text/plain"), b"oops"),
            Ok(Parsed::Text(String::new()))
        );
        assert_eq!(parse_success(None, b"[1]"), Ok(Parsed::Text(String::new())));
        let body = json!({"status": "completed", "output": [
            {"type": "message", "content": [{"type": "output_text", "text": "a"}, {"type": "refusal", "refusal": "no"}, {"type": "output_text", "text": "b"}]},
            {"type": "reasoning"}]});
        assert_eq!(
            parse_success(
                Some("application/json; charset=utf-8"),
                body.to_string().as_bytes()
            ),
            Ok(Parsed::Text("ab".into()))
        );
        assert_eq!(
            parse_success(Some("text/html"), body.to_string().as_bytes()),
            Ok(Parsed::Text("ab".into()))
        );
        // OAI-16: incomplete is discarded with its reason.
        let body = json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": []});
        assert_eq!(
            parse_success(Some("application/json"), body.to_string().as_bytes()),
            Ok(Parsed::Incomplete {
                reason: "max_output_tokens".into(),
                details: "reason='max_output_tokens'".into()
            })
        );
        // OAI-21.
        let failed = |code: &str| {
            json!({"status": "failed", "error": {"code": code, "message": "m"}}).to_string()
        };
        match parse_success(Some("application/json"), failed("server_error").as_bytes()) {
            Ok(Parsed::Failed { retryable, .. }) => assert!(retryable),
            other => panic!("{other:?}"),
        }
        match parse_success(
            Some("application/json"),
            failed("invalid_image_url").as_bytes(),
        ) {
            Ok(Parsed::Failed {
                retryable, error, ..
            }) => {
                assert!(!retryable);
                assert_eq!(error, "code='invalid_image_url' message='m'");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn retry_schedule() {
        // CLI-25: tries 1 and 2 are followed by another try; try 3 is final.
        assert_eq!(retry_delay_s(1), Some(60));
        assert_eq!(retry_delay_s(2), Some(180));
        assert_eq!(retry_delay_s(3), None);
    }

    #[test]
    fn extract_jobs_logs() {
        // OAI-04 and the other §8.7.6 lines.
        let e = extract_jobs("[\"not\", \"objects\"]");
        assert!(e.jobs.is_empty());
        assert_eq!(
            e.log,
            Some((
                Level::Warning,
                "⚠️ JSON array contained no dict objects (preview: [\"not\", \"objects\"]...)"
                    .into()
            ))
        );
        assert_eq!(
            extract_jobs("{\"jobs\": []}").log,
            Some((Level::Info, "📭 OpenAI reported no job postings".into()))
        );
        assert!(extract_jobs("{not valid json}")
            .log
            .unwrap()
            .1
            .starts_with("⚠️ No JSON payload detected"));
        assert!(extract_jobs("{\"foo\": 1}")
            .log
            .unwrap()
            .1
            .starts_with("⚠️ OpenAI JSON did not contain job objects"));
        assert_eq!(extract_jobs("").log, None);
        let canned = extract_jobs(CANNED_OUTPUT);
        assert_eq!(canned.jobs.len(), 3);
    }

    #[test]
    fn candidate_cap() {
        let mut text = "[1] ".repeat(MAX_CANDIDATES);
        text.push_str("{\"jobs\": [{\"job_title\": \"late\"}]}");
        assert!(extract_jobs(&text).jobs.is_empty());
        let mut text = "[1] ".repeat(MAX_CANDIDATES - 1);
        text.push_str("{\"jobs\": [{\"job_title\": \"late\"}]}");
        assert_eq!(extract_jobs(&text).jobs.len(), 1);
    }
}
