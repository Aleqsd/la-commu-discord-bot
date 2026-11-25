//! F4: source phase 1, the page fetch and extraction (`t:"fetch"`). The result is a page record
//! (design 5.3.8) stored in the DO for phase 2.

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{hand_off, send_messages, settle, Ctx, Disposition, FlowError, Runtime};
use crate::config::AcceptEncoding;
use crate::extract::{self, synthetic, Extracted, Limits, PageInput};
use crate::fetch::{self, FetchSettings};
use crate::io::Logger;
use crate::messages;
use crate::queue_msg::{Message, ProbeOptions, SourceKind};
use crate::store_api::{Phase, RequestKind, SourceDone, SourceStart, SourceStartResponse};

/// Phase-1 time allowed on top of `REQUEST_TIMEOUT` (`max_phase_ms`).
pub const FETCH_PHASE_SLACK_MS: u64 = 30_000;
/// Prefix of the in-process synthetic pages of probes.
pub const SYNTHETIC_PREFIX: &str = "synthetic:";

/// Extraction details kept for `probe` requests only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageDebug {
    pub links: Vec<String>,
    pub labels: Vec<Option<String>>,
    pub kept_tags: usize,
    pub scanned_tags: usize,
    pub stopped: Option<String>,
    pub bytes: usize,
    pub offset: usize,
    pub codec: String,
    /// Reads made on the response stream (`FetchedPage::chunks`; 0 for a synthetic page). The
    /// body crosses into wasm in one copy whatever this count (design 5.1, M1).
    #[serde(default)]
    pub chunks: usize,
}

/// The phase-1 output stored in the DO (design 5.3.8).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRecord {
    pub v: u8,
    pub final_url: String,
    /// At most 30,000 code points.
    pub text: String,
    /// The prompt's links section (spec §8.4), `""` without usable links.
    pub links_section: String,
    /// The page links that `resolve_page_job_url` can accept.
    pub https_links: Vec<String>,
    /// STR-N10 when a cap stopped the scan.
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debug: Option<PageDebug>,
}

impl PageRecord {
    /// Builds the record of an extracted page; `source_url` is the original reference URL.
    pub fn build(
        extracted: &Extracted,
        final_url: &str,
        source_url: &str,
        debug: bool,
    ) -> PageRecord {
        let notes = if extracted.needs_cap_note() {
            vec![messages::partial_page(source_url)]
        } else {
            Vec::new()
        };
        PageRecord {
            v: 1,
            final_url: final_url.to_string(),
            text: extracted.text.clone(),
            links_section: extracted.links_section(source_url),
            https_links: extracted
                .https_links()
                .into_iter()
                .map(str::to_string)
                .collect(),
            notes,
            debug: debug.then(|| PageDebug {
                links: extracted.links.clone(),
                labels: extracted.labels.clone(),
                kept_tags: extracted.kept_tags,
                scanned_tags: extracted.scanned_tags,
                stopped: extracted.stop.map(|s| s.as_str().to_string()),
                bytes: extracted.input_len,
                offset: extracted.stop_offset,
                codec: extracted.codec.to_string(),
                chunks: 0,
            }),
        }
    }
}

fn empty_jobs() -> Box<RawValue> {
    RawValue::from_string("[]".to_string()).unwrap_or_default()
}

/// Logs why a source message stops early, sends what the DO claimed, and acks (F4 step 1).
///
/// An `ended` source can come with claims and a finalize: the message is a redelivery after
/// the call that ended the source (`/source_done`, or a deadline abandon), whose sends failed,
/// and it re-sends them (design 2.4, m5, P10).
pub async fn stopped<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    idx: u32,
    url: &str,
    what: &str,
    start: &SourceStartResponse,
    probe: Option<&ProbeOptions>,
) -> Result<Disposition, FlowError> {
    let reason = start.reason.as_deref().unwrap_or("gone");
    if reason == "deadline" {
        ctx.log.warn(&format!(
            "⏰ Stopped waiting for {url}: request {rid} passed its deadline"
        ));
    } else {
        ctx.log.debug(&format!(
            "🗑️ Dropped {what} for request {rid} source {idx}: {reason}"
        ));
        if start.claimed.is_empty() && !start.finalize {
            return Ok(Disposition::Ack);
        }
        ctx.log.debug(&format!(
            "📨 Re-sending {} claimed source(s){} of request {rid}",
            start.claimed.len(),
            if start.finalize {
                " and the finalize"
            } else {
                ""
            }
        ));
    }
    hand_off(ctx, rid, &start.claimed, start.finalize, probe).await?;
    Ok(Disposition::Ack)
}

/// Records a source that produced no job (`source_done` with its issues) and hands off.
pub async fn finish_without_jobs<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    idx: u32,
    issues: Vec<String>,
    retryable: bool,
    probe: Option<&ProbeOptions>,
) -> Result<Disposition, FlowError> {
    let answer = ctx
        .store()
        .source_done(&SourceDone {
            rid: rid.to_string(),
            idx,
            issues,
            retryable,
            job_count: 0,
            jobs: empty_jobs(),
            lanes: ctx.lanes(),
            jobs_max: ctx.jobs_max(),
        })
        .await?;
    super::parse_phase::after_source_done(ctx, rid, answer, probe).await
}

/// Handles a `fetch` message.
pub async fn run<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    idx: u32,
    url: &str,
    probe: Option<&ProbeOptions>,
) -> Disposition {
    let result = run_inner(ctx, rid, idx, url, probe).await;
    settle(&ctx.log, "fetch", rid, result)
}

async fn run_inner<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    idx: u32,
    url: &str,
    probe: Option<&ProbeOptions>,
) -> Result<Disposition, FlowError> {
    let store = ctx.store();
    let max_phase_ms = ctx
        .config
        .request_timeout_ms()
        .saturating_add(FETCH_PHASE_SLACK_MS);
    let start = store
        .source_start(&SourceStart {
            rid: rid.to_string(),
            idx,
            phase: Phase::Fetch,
            max_phase_ms: i64::try_from(max_phase_ms).unwrap_or(i64::MAX),
            lanes: ctx.lanes(),
            jobs_max: ctx.jobs_max(),
        })
        .await?;
    if !start.go {
        return stopped(ctx, rid, idx, url, "fetch", &start, probe).await;
    }
    let parse = Message::parse(rid, idx, url, SourceKind::Page, 1, probe.cloned());
    if start.page_stored {
        // A previous delivery stored the page but did not enqueue phase 2.
        send_messages(&ctx.queues, &[(parse, 0)]).await?;
        return Ok(Disposition::Ack);
    }
    let degrade = start.degrade;
    let limits: Limits = ctx.config.extract_limits.degraded(degrade);
    let divisor = match degrade {
        0 => 1,
        1 => 2,
        _ => 4,
    };
    let accept_encoding = match probe.and_then(|p| p.accept_encoding.as_deref()) {
        Some("identity") => AcceptEncoding::Identity,
        Some("default") => AcceptEncoding::Default,
        _ => ctx.config.accept_encoding,
    };
    let settings = FetchSettings {
        timeout_s: ctx.config.request_timeout_s,
        max_bytes: ctx.config.max_scrape_bytes / divisor,
        declared_max: ctx.config.max_scrape_bytes,
        accept_encoding,
    };
    ctx.log.info(&format!("🌐 Parsing job page: {url}"));
    let is_probe = start.kind == Some(RequestKind::Probe);
    let synthetic_kind = url.strip_prefix(SYNTHETIC_PREFIX).filter(|_| is_probe);
    let (body, media_type, charset, final_url, source_url, chunks) = match synthetic_kind {
        Some(kind) => match synthetic::page(kind, synthetic::BENCH_BYTES) {
            Some(page) => (
                page.into_bytes(),
                "text/html".to_string(),
                Some("utf-8".to_string()),
                synthetic::SYNTHETIC_SOURCE.to_string(),
                synthetic::SYNTHETIC_SOURCE,
                0,
            ),
            None => {
                ctx.log
                    .warn(&format!("⚠️ Failed to fetch {url}: unknown synthetic page"));
                return finish_without_jobs(
                    ctx,
                    rid,
                    idx,
                    vec![messages::fetch_failed(url)],
                    false,
                    probe,
                )
                .await;
            }
        },
        None => match fetch::fetch_page(&ctx.page, &ctx.timer, &ctx.log, url, &settings).await {
            Some(page) => (
                page.body,
                page.media_type,
                page.charset,
                page.final_url,
                url,
                page.chunks,
            ),
            None => {
                return finish_without_jobs(
                    ctx,
                    rid,
                    idx,
                    vec![messages::fetch_failed(url)],
                    false,
                    probe,
                )
                .await;
            }
        },
    };
    let extracted = extract::extract(
        &PageInput {
            body: &body,
            media_type: &media_type,
            charset: charset.as_deref(),
            final_url: &final_url,
            source_url,
        },
        &limits,
    );
    // The body is not needed any more (m11).
    drop(body);
    if extracted.text.is_empty() {
        ctx.log.warn(&format!("⚠️ Empty text after parsing {url}"));
        return finish_without_jobs(
            ctx,
            rid,
            idx,
            vec![messages::fetch_failed(url)],
            false,
            probe,
        )
        .await;
    }
    ctx.log.info(&format!(
        "✅ Extracted text and {} link(s) from {url}",
        extracted.links.len()
    ));
    for line in extracted.cap_warnings(url) {
        ctx.log.warn(&line);
    }
    let mut record = PageRecord::build(&extracted, &final_url, source_url, is_probe);
    if let Some(debug) = record.debug.as_mut() {
        debug.chunks = chunks;
    }
    if source_url != url {
        // Synthetic probe pages: the note names the probe source.
        record.notes = if extracted.needs_cap_note() {
            vec![messages::partial_page(url)]
        } else {
            Vec::new()
        };
    }
    let bytes = serde_json::to_vec(&record).map_err(|e| FlowError::Internal(e.to_string()))?;
    let stored = store.put_page(rid, idx, bytes).await?;
    if !stored.ok {
        ctx.log.debug(&format!(
            "🗑️ Dropped fetch for request {rid} source {idx}: {}",
            stored.reason.as_deref().unwrap_or("ended")
        ));
        return Ok(Disposition::Ack);
    }
    send_messages(&ctx.queues, &[(parse, 0)]).await?;
    Ok(Disposition::Ack)
}
