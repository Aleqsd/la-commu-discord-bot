//! F5: source phase 2, the OpenAI call and the job post-processing (`t:"parse"`), with the
//! per-source retries of D9 (`post`/`probe`: 3 tries; `preview`: 1).

use rustc_hash::FxHashSet;
use serde_json::value::RawValue;

use super::fetch_phase::{finish_without_jobs, stopped, PageRecord};
use super::{hand_off, send_messages, settle, Ctx, Disposition, FlowError, Runtime};
use crate::io::{Level, Logger, Timer};
use crate::jobs::{self, JobObject};
use crate::openai::{self, OpenAiFailure};
use crate::queue_msg::{Message, ProbeOptions, SourceKind};
use crate::store_api::{Phase, RequestKind, SourceDone, SourceDoneResponse, SourceStart};
use crate::{messages, prompts};

/// Phase-2 time allowed on top of two OpenAI attempts (`max_phase_ms`).
pub const PARSE_PHASE_SLACK_MS: u64 = 30_000;
/// Tries per source for `post` and `probe`.
pub const MAX_TRIES: u8 = 3;
/// The per-attempt timeout leaves this much before the hard stop.
pub const HARD_STOP_MARGIN_MS: u64 = 10_000;

/// Sends the claims and the finalize a `source_done` answer asks for, then acks.
pub async fn after_source_done<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    answer: SourceDoneResponse,
    probe: Option<&ProbeOptions>,
) -> Result<Disposition, FlowError> {
    match answer {
        SourceDoneResponse::Recorded { finalize, claimed }
        | SourceDoneResponse::Duplicate { finalize, claimed } => {
            hand_off(ctx, rid, &claimed, finalize, probe).await?;
        }
        SourceDoneResponse::Late | SourceDoneResponse::Gone => {}
    }
    Ok(Disposition::Ack)
}

/// Handles a `parse` message.
pub async fn run<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    idx: u32,
    url: &str,
    kind: SourceKind,
    attempt: u8,
    probe: Option<&ProbeOptions>,
) -> Disposition {
    let result = run_inner(ctx, rid, idx, url, kind, attempt, probe).await;
    settle(&ctx.log, "parse", rid, result)
}

/// What the OpenAI step produced for one source.
struct Outcome {
    issues: Vec<String>,
    retryable: bool,
    jobs: Vec<JobObject>,
}

#[allow(clippy::too_many_arguments)]
async fn run_inner<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    idx: u32,
    url: &str,
    kind: SourceKind,
    attempt: u8,
    probe: Option<&ProbeOptions>,
) -> Result<Disposition, FlowError> {
    let store = ctx.store();
    let response_ms = ctx.config.response_timeout_ms();
    let max_phase_ms = response_ms
        .saturating_mul(2)
        .saturating_add(PARSE_PHASE_SLACK_MS);
    let start = store
        .source_start(&SourceStart {
            rid: rid.to_string(),
            idx,
            phase: Phase::Parse,
            max_phase_ms: i64::try_from(max_phase_ms).unwrap_or(i64::MAX),
            lanes: ctx.lanes(),
            jobs_max: ctx.jobs_max(),
        })
        .await?;
    if !start.go {
        return stopped(ctx, rid, idx, url, "parse", &start, probe).await;
    }
    let request_kind = start.kind.unwrap_or(RequestKind::Post);
    let openai_cfg = &ctx.config.openai;
    // The prompt (page: from the stored record; image: by URL).
    let (body, record) = match kind {
        SourceKind::Page => {
            let Some(raw) = store.get_page(rid, idx).await? else {
                return finish_without_jobs(
                    ctx,
                    rid,
                    idx,
                    vec![messages::internal_error(url)],
                    false,
                    probe,
                )
                .await;
            };
            let record: PageRecord = match serde_json::from_slice(&raw) {
                Ok(r) => r,
                Err(_) => {
                    return finish_without_jobs(
                        ctx,
                        rid,
                        idx,
                        vec![messages::internal_error(url)],
                        false,
                        probe,
                    )
                    .await;
                }
            };
            let prompt = prompts::text_prompt(url, &record.text, &record.links_section);
            (prompts::text_request(openai_cfg, &prompt), Some(record))
        }
        SourceKind::Image => {
            ctx.log.info(&format!("🖼️ Parsing job image: {url}"));
            let prompt = prompts::image_prompt(url);
            (prompts::image_request(openai_cfg, &prompt, url), None)
        }
    };
    let now = ctx.timer.now_ms();
    let hard_at = u64::try_from(start.hard_at).unwrap_or(u64::MAX);
    let timeout_ms = response_ms
        .min(
            hard_at
                .saturating_sub(now)
                .saturating_sub(HARD_STOP_MARGIN_MS),
        )
        .max(1_000);
    let result = if probe.is_some_and(|p| p.canned_openai) {
        openai::finish_success(
            &ctx.log,
            Some("application/json"),
            openai::canned_response_body().as_bytes(),
        )
    } else {
        let endpoint = format!("{}/responses", openai_cfg.base_url);
        openai::call(
            &ctx.openai,
            &ctx.timer,
            &ctx.log,
            &endpoint,
            body,
            timeout_ms,
        )
        .await
    };
    let outcome = match result {
        Ok(text) => {
            let extraction = openai::extract_jobs(&text);
            if let Some((level, line)) = &extraction.log {
                ctx.log.log(*level, line);
            }
            let mut found = extraction.jobs;
            if found.is_empty() {
                let issue = match kind {
                    SourceKind::Page => messages::parse_failed_page(url),
                    SourceKind::Image => messages::parse_failed_image(url),
                };
                Outcome {
                    issues: vec![issue],
                    retryable: false,
                    jobs: Vec::new(),
                }
            } else {
                let mut issues = Vec::new();
                let max = ctx.config.max_jobs_per_source;
                let n = found.len();
                let ignored = jobs::cap_jobs(&mut found, max);
                if ignored > 0 {
                    ctx.log
                        .warn(&format!("✂️ Kept {max} of {n} jobs from {url}"));
                    issues.push(messages::source_job_cap(max, url, ignored));
                }
                match &record {
                    Some(record) => {
                        let links: FxHashSet<&str> =
                            record.https_links.iter().map(String::as_str).collect();
                        for line in
                            jobs::post_process_page_jobs(&mut found, url, |l| links.contains(l))
                        {
                            ctx.log.warn(&line);
                        }
                        ctx.log
                            .info(&format!("📦 Parsed {} job(s) from {url}", found.len()));
                    }
                    None => {
                        jobs::post_process_image_jobs(&mut found, url);
                        ctx.log.info(&format!(
                            "📦 Parsed {} job(s) from image {url}",
                            found.len()
                        ));
                    }
                }
                Outcome {
                    issues,
                    retryable: false,
                    jobs: found,
                }
            }
        }
        Err(OpenAiFailure::Truncated(reason)) => Outcome {
            issues: vec![messages::openai_truncated(&reason, url)],
            retryable: false,
            jobs: Vec::new(),
        },
        Err(OpenAiFailure::Failed {
            error_type,
            retryable,
        }) => {
            if retryable && request_kind != RequestKind::Preview && attempt < MAX_TRIES {
                if let Some(delay_s) = openai::retry_delay_s(attempt) {
                    let later = ctx.timer.now_ms() + u64::from(delay_s) * 1000 + max_phase_ms;
                    if later < hard_at {
                        let next = attempt + 1;
                        ctx.log.warn(&format!(
                            "⏳ Retrying {url} in {delay_s}s (attempt {next}/{MAX_TRIES}): {error_type}"
                        ));
                        send_messages(
                            &ctx.queues,
                            &[(
                                Message::parse(rid, idx, url, kind, next, probe.cloned()),
                                delay_s,
                            )],
                        )
                        .await?;
                        return Ok(Disposition::Ack);
                    }
                }
            }
            Outcome {
                issues: vec![messages::openai_failed(&error_type, url)],
                retryable,
                jobs: Vec::new(),
            }
        }
    };
    // Issues in emission order: the page notes (STR-N10), then the outcome issue and STR-N12.
    let mut issues = record.map(|r| r.notes).unwrap_or_default();
    issues.extend(outcome.issues);
    let jobs_json =
        serde_json::to_string(&outcome.jobs).map_err(|e| FlowError::Internal(e.to_string()))?;
    let jobs_raw =
        RawValue::from_string(jobs_json).map_err(|e| FlowError::Internal(e.to_string()))?;
    let answer = store
        .source_done(&SourceDone {
            rid: rid.to_string(),
            idx,
            issues,
            retryable: outcome.retryable,
            job_count: u32::try_from(outcome.jobs.len()).unwrap_or(u32::MAX),
            jobs: jobs_raw,
            lanes: ctx.lanes(),
            jobs_max: ctx.jobs_max(),
        })
        .await?;
    after_source_done(ctx, rid, answer, probe).await
}

/// Logs a `_extract_jobs` line at its level (helper for callers outside this module).
pub fn log_extraction<L: Logger>(log: &L, line: Option<&(Level, String)>) {
    if let Some((level, text)) = line {
        log.log(*level, text);
    }
}
