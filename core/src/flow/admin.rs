//! F12: the admin routes (`/admin/*`, `Authorization: Bearer ADMIN_TOKEN`, checked by the
//! caller with `core::http::admin_authorized`): history import/export, request counts, probes
//! that run the real F4/F5 path, and the CPU probes of gate 5.7.4a.

use serde::Deserialize;
use serde_json::json;

use super::{claim_message, send_messages, Ctx, Runtime};
use crate::http::{cpu_burn, query_param, AdminRoute, HttpReply};
use crate::io::{Logger, Timer};
use crate::queue_msg::{delay_from_ms, Message, ProbeOptions, SourceKind, TimerStage, VERSION};
use crate::reference;
use crate::snowflake;
use crate::store_api::{AdmitRequest, AdmitResponse, RequestKind, SourceSpec};

/// A page of a probe: a URL, or an in-process synthetic page.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum ProbePage {
    Url(String),
    Synthetic { synthetic: String },
}

/// `POST /admin/probe` body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ProbeSpec {
    #[serde(default)]
    pub pages: Vec<ProbePage>,
    #[serde(default)]
    pub images: Vec<String>,
    /// `canned` (default) or `real`.
    #[serde(default)]
    pub openai: Option<String>,
    #[serde(default)]
    pub accept_encoding: Option<String>,
}

/// `POST /admin/probe/cpu` body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CpuSpec {
    pub iterations: u64,
    #[serde(rename = "where", default = "default_where")]
    pub place: String,
}

fn default_where() -> String {
    "http".to_string()
}

fn error(status: u16, message: &str) -> HttpReply {
    HttpReply::json(status, json!({ "error": message }).to_string())
}

fn store_error(e: impl std::fmt::Display) -> HttpReply {
    error(503, &format!("store unavailable: {e}"))
}

/// Handles an authorized admin route. `query` is the raw query string; `random_hex` gives the
/// new probe id (16 hex characters from the glue's random source).
pub async fn handle<R: Runtime>(
    ctx: &Ctx<R>,
    route: AdminRoute,
    query: &str,
    body: &[u8],
    random_hex: &str,
) -> HttpReply {
    let store = ctx.store();
    match route {
        AdminRoute::HistoryImport => {
            let text = String::from_utf8_lossy(body).into_owned();
            match store.history_import(text).await {
                Ok(r) => {
                    ctx.log.info(&format!(
                        "🗄️ History import: {} line(s), {} upserted",
                        r.received, r.upserted
                    ));
                    HttpReply::json(200, json!(r).to_string())
                }
                Err(e) => store_error(e),
            }
        }
        AdminRoute::HistoryExport => match store.history_export().await {
            Ok(text) => HttpReply::text(200, text),
            Err(e) => store_error(e),
        },
        AdminRoute::HistoryCount => match store.history_count().await {
            Ok(c) => HttpReply::json(200, json!(c).to_string()),
            Err(e) => store_error(e),
        },
        AdminRoute::HistoryDelete => {
            let Some(key) = query_param(query, "key").filter(|k| !k.is_empty()) else {
                return error(400, "missing key");
            };
            match store.history_delete(&key).await {
                Ok(d) => HttpReply::json(200, json!(d).to_string()),
                Err(e) => store_error(e),
            }
        }
        AdminRoute::Requests => match store.requests().await {
            Ok(c) => HttpReply::json(200, json!(c).to_string()),
            Err(e) => store_error(e),
        },
        AdminRoute::ProbeGet(id) => match store.probe(&id).await {
            Ok(Some(view)) => HttpReply::json(200, view),
            Ok(None) => error(404, "no such probe"),
            Err(e) => store_error(e),
        },
        AdminRoute::Probe => match serde_json::from_slice::<ProbeSpec>(body) {
            Ok(spec) => create_probe(ctx, spec, random_hex).await,
            Err(e) => error(400, &format!("invalid probe: {e}")),
        },
        AdminRoute::ProbeCpu => {
            let spec = match serde_json::from_slice::<CpuSpec>(body) {
                Ok(s) => s,
                Err(e) => return error(400, &format!("invalid cpu probe: {e}")),
            };
            match spec.place.as_str() {
                "http" => {
                    let checksum = cpu_burn(spec.iterations);
                    HttpReply::json(200, json!({"ok": true, "checksum": checksum}).to_string())
                }
                "queue" => {
                    let message = Message::CpuProbe {
                        v: VERSION,
                        iterations: spec.iterations,
                    };
                    match send_messages(&ctx.queues, &[(message, 0)]).await {
                        Ok(()) => {
                            HttpReply::json(200, json!({"ok": true, "queued": true}).to_string())
                        }
                        Err(e) => error(503, &format!("queue unavailable: {e}")),
                    }
                }
                "do" => match store.cpu_probe(spec.iterations).await {
                    Ok(()) => HttpReply::json(200, json!({"ok": true}).to_string()),
                    Err(e) => store_error(e),
                },
                _ => error(400, "where must be http, queue or do"),
            }
        }
    }
}

/// `POST /admin/probe`: a `probe` request on the real F4/F5 path (no Discord, no rate limit;
/// it counts toward the daily budget).
async fn create_probe<R: Runtime>(ctx: &Ctx<R>, spec: ProbeSpec, random_hex: &str) -> HttpReply {
    let canned = match spec.openai.as_deref() {
        None | Some("canned") => true,
        Some("real") => false,
        Some(_) => return error(400, "openai must be canned or real"),
    };
    let accept_encoding = match spec.accept_encoding.as_deref() {
        None => None,
        Some(v @ ("default" | "identity")) => Some(v.to_string()),
        Some(_) => return error(400, "accept_encoding must be default or identity"),
    };
    let options = ProbeOptions {
        canned_openai: canned,
        accept_encoding,
    };
    let mut sources = Vec::new();
    for page in &spec.pages {
        let url = match page {
            ProbePage::Url(u) => u.clone(),
            ProbePage::Synthetic { synthetic } => {
                format!("{}{synthetic}", super::fetch_phase::SYNTHETIC_PREFIX)
            }
        };
        let host_key = reference::host_key(&url);
        sources.push((url, SourceKind::Page, host_key));
    }
    for image in &spec.images {
        sources.push((image.clone(), SourceKind::Image, String::new()));
    }
    if sources.is_empty() {
        return error(400, "a probe needs at least one page or image");
    }
    let id = format!("probe-{random_hex}");
    let now = ctx.timer.now_ms();
    let request = AdmitRequest {
        id: id.clone(),
        kind: RequestKind::Probe,
        guild_id: String::new(),
        user_id: String::new(),
        app_id: String::new(),
        token: String::new(),
        created_ms: i64::try_from(now).unwrap_or(i64::MAX),
        trusted: true,
        hour_limit: 0,
        day_limit: 0,
        lanes: ctx.lanes(),
        sources_max: ctx.config.daily_sources_max,
        rows_max: ctx.config.daily_rows_max,
        pre_issues: Vec::new(),
        sources: sources
            .into_iter()
            .enumerate()
            .map(|(i, (url, kind, host_key))| SourceSpec {
                idx: u32::try_from(i).unwrap_or(u32::MAX),
                url,
                kind,
                host_key,
            })
            .collect(),
    };
    let answer = match ctx.store().probe_admit(&request).await {
        Ok(a) => a,
        Err(e) => return store_error(e),
    };
    match answer {
        AdmitResponse::Admitted { claimed, .. } => {
            let delay = delay_from_ms(snowflake::SUMMARY_AFTER_MS);
            let mut messages = vec![(Message::timer(&id, TimerStage::Summary), delay)];
            messages.extend(
                claimed
                    .iter()
                    .map(|c| (claim_message(&id, c, Some(&options)), 0)),
            );
            if let Err(e) = send_messages(&ctx.queues, &messages).await {
                return error(503, &format!("queue unavailable: {e}"));
            }
            ctx.log.info(&format!(
                "🧪 Probe {id} queued with {} source(s)",
                request.sources.len()
            ));
            HttpReply::json(
                200,
                json!({"id": id, "sources": request.sources.len(), "claimed": claimed.len()})
                    .to_string(),
            )
        }
        AdmitResponse::OverBudget { meter, reset_unix } => HttpReply::json(
            429,
            json!({"error": "over_budget", "meter": meter, "reset_unix": reset_unix}).to_string(),
        ),
        other => HttpReply::json(
            409,
            json!({"error": "not admitted", "answer": other}).to_string(),
        ),
    }
}
