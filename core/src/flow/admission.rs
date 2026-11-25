//! F1 (after the glue's Ed25519 check), F2 `/jobbot status` and F3 `/jobbot post|preview`
//! admission (spec §3.2-3.5, design F1-F3).

use std::future::Future;
use std::pin::Pin;

use futures_util::future::{join, select, Either};
use futures_util::pin_mut;

use super::{send_messages, BlockedMemo, Ctx, Runtime};
use crate::discord::{Command, Interaction, INTERACTION_COMMAND, INTERACTION_PING};
use crate::discord_http::{channel_ids, DiscordClient};
use crate::embeds;
use crate::http::HttpReply;
use crate::io::{Logger, StoreError, Timer};
use crate::limits;
use crate::messages;
use crate::queue_msg::{delay_from_ms, Message, TimerStage};
use crate::reference;
use crate::snowflake::{self, Deadlines};
use crate::store_api::{
    AbortAdmission, AdmitRequest, AdmitResponse, RequestKind, SourceSpec, StoreClient,
};

/// The admission answer must leave before Discord's 3 s deadline (m1).
pub const ADMISSION_DEADLINE_MS: u64 = 2_300;
/// Pauses before the second to fifth attempt to undo an admission (about 7.5 s in all, well
/// within the time `wait_until` leaves after the answer).
pub const UNDO_RETRY_MS: [u64; 4] = [500, 1_000, 2_000, 4_000];
/// `status` waits this long for the guild channel list.
pub const STATUS_TIMEOUT_MS: u64 = 1_500;

/// Work to finish after the answer was sent (`ctx.wait_until`).
pub type Continuation = Pin<Box<dyn Future<Output = ()>>>;

/// The answer to an interaction, and work to finish in `wait_until`.
pub struct InteractionReply {
    pub reply: HttpReply,
    pub continuation: Option<Continuation>,
}

impl InteractionReply {
    fn now(reply: HttpReply) -> Self {
        InteractionReply {
            reply,
            continuation: None,
        }
    }
}

fn json(body: String) -> HttpReply {
    HttpReply::json(200, body)
}

fn unauthorized() -> HttpReply {
    HttpReply::text(401, "invalid request signature".to_string())
}

/// F1 steps 4-6 shared with the misconfigured path: parse, staleness, PING.
fn preflight<L: Logger>(raw: &[u8], now_ms: u64, log: &L) -> Result<Interaction, HttpReply> {
    let interaction = Interaction::parse(raw)
        .map_err(|_| HttpReply::text(400, "invalid interaction".to_string()))?;
    if let Some(t0) = snowflake::t0_ms(&interaction.id) {
        let age_ms = now_ms.saturating_sub(t0);
        if age_ms > snowflake::STALE_AFTER_MS {
            log.debug(&format!(
                "🔐 Rejected interaction: created {} s ago",
                age_ms / 1000
            ));
            return Err(unauthorized());
        }
    }
    if interaction.kind == INTERACTION_PING {
        return Err(json(embeds::pong()));
    }
    Ok(interaction)
}

/// F1 when the configuration does not parse: PING still answers (endpoint validation works),
/// every command gets STR-N6.
pub fn handle_without_config<L: Logger>(raw: &[u8], now_ms: u64, log: &L) -> HttpReply {
    match preflight(raw, now_ms, log) {
        Err(reply) => reply,
        Ok(_) => json(embeds::ephemeral_content(messages::MISCONFIGURED)),
    }
}

/// F1 after the signature check: dispatches PING and the `/jobbot` subcommands.
/// `received_ms` is when the request arrived (the admission race counts from it).
pub async fn handle_interaction<R: Runtime>(
    ctx: &Ctx<R>,
    raw: &[u8],
    received_ms: u64,
) -> InteractionReply {
    let interaction = match preflight(raw, received_ms, &ctx.log) {
        Ok(i) => i,
        Err(reply) => return InteractionReply::now(reply),
    };
    if interaction.kind != INTERACTION_COMMAND {
        return InteractionReply::now(json(embeds::ephemeral_content(messages::UNKNOWN_COMMAND)));
    }
    match interaction.command() {
        Command::Status => InteractionReply::now(status(ctx, &interaction).await),
        command @ (Command::Post { .. } | Command::Preview { .. }) => {
            admit(ctx, &interaction, command, received_ms).await
        }
        Command::Unknown => {
            InteractionReply::now(json(embeds::ephemeral_content(messages::UNKNOWN_COMMAND)))
        }
    }
}

/// F2: `/jobbot status` (not rate-limited, not deferred, no trust check).
pub async fn status<R: Runtime>(ctx: &Ctx<R>, interaction: &Interaction) -> HttpReply {
    let Some(guild_id) = interaction.guild() else {
        return json(embeds::ephemeral_content(messages::RUN_IN_SERVER));
    };
    let client = DiscordClient::new(&ctx.discord, &ctx.timer, &ctx.log, 1);
    let store = ctx.store();
    let (channels, cache) = join(
        client.guild_channels(guild_id, 1, STATUS_TIMEOUT_MS),
        store.channels(guild_id),
    )
    .await;
    let cache = cache.unwrap_or_else(|e| {
        ctx.log
            .warn(&format!("⚠️ Could not read the channel cache: {e}"));
        Vec::new()
    });
    let configured_rows: Vec<&str> = cache
        .iter()
        .filter(|row| {
            ctx.config
                .channel_for(&row.team)
                .is_some_and(|id| id.to_string() == row.channel_id)
        })
        .map(|row| row.channel_id.as_str())
        .collect();
    let found: Vec<String> = match channels {
        Ok(success) => channel_ids(&success),
        Err(_) => configured_rows.iter().map(|s| s.to_string()).collect(),
    };
    let lines: Vec<String> = ctx
        .config
        .team_channels
        .iter()
        .map(|(team, id)| {
            if found.iter().any(|f| *f == id.to_string()) {
                messages::status_found(team, *id)
            } else {
                messages::status_missing(team, *id)
            }
        })
        .collect();
    json(embeds::ephemeral_embed(&embeds::status_embed(
        &lines,
        configured_rows.len(),
    )))
}

/// What the admission work produced.
enum Admission {
    /// A Store answer other than `admitted`.
    Answer(AdmitResponse),
    /// Admitted and every message sent; `sources` is the number of sources started now (the
    /// claimed ones, at most `SOURCE_LANES`).
    Queued { sources: usize },
    /// Admitted, but a send failed: the admission is to be undone.
    SendFailed { error: String },
    /// The Store could not be reached, or its answer was lost: the admission may exist.
    StoreFailed(StoreError),
}

/// The rate stamp of an admission that created no request (`admitted_empty`). An admission
/// with a request needs none: the Store releases the stamp recorded with the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LoneStamp {
    id: i64,
    ms: Option<i64>,
}

/// `/v1/admit`, then the summary timer (first, m9) and the claimed sources.
async fn admit_and_enqueue<R: Runtime>(
    store: R::Store,
    queues: R::Queues,
    request: AdmitRequest,
    timer_delay_s: u32,
) -> Admission {
    let client = StoreClient::new(&store);
    let answer = match client.admit(&request).await {
        Ok(a) => a,
        Err(e) => return Admission::StoreFailed(e),
    };
    let AdmitResponse::Admitted { claimed, .. } = answer else {
        return Admission::Answer(answer);
    };
    let mut messages = vec![(
        Message::timer(&request.id, TimerStage::Summary),
        timer_delay_s,
    )];
    let timer_sent = send_messages(&queues, &messages).await;
    let sent = match timer_sent {
        Ok(()) => {
            messages = claimed
                .iter()
                .map(|c| (super::claim_message(&request.id, c, None), 0))
                .collect();
            send_messages(&queues, &messages).await
        }
        Err(e) => Err(e),
    };
    match sent {
        Ok(()) => Admission::Queued {
            sources: claimed.len(),
        },
        Err(e) => Admission::SendFailed {
            error: e.to_string(),
        },
    }
}

/// Undoes an admission the user was told did not start (`/v1/abort_admission`, the Python
/// release-on-expired-defer rule), retried a few times. Left in place, it would hold the user's
/// rate slot and the daily budget until the 48 h GC, show in `/admin/requests`, and run; once
/// it is undone, its queued sources and timer find no request and do nothing. The Store
/// releases the stamp recorded with the request; `stamp` names the stamp of an admission that
/// created no request, released only with its user (`user_id`): a retried undo must not delete
/// a stamp that reused its id.
async fn undo_admission<R: Runtime>(
    store: R::Store,
    timer: R::Timer,
    log: R::Log,
    id: String,
    user_id: String,
    stamp: Option<LoneStamp>,
) {
    let client = StoreClient::new(&store);
    let request = AbortAdmission {
        id: id.clone(),
        stamp_id: stamp.map(|s| s.id),
        user_id: stamp.map(|_| user_id),
        stamp_ms: stamp.and_then(|s| s.ms),
    };
    let mut failure = None;
    for pause in std::iter::once(0).chain(UNDO_RETRY_MS) {
        if pause > 0 {
            timer.sleep(pause).await;
        }
        match client.abort_admission(&request).await {
            Ok(answer) => {
                if answer.kept {
                    log.warn(&format!(
                        "⚠️ Interaction {id} started dispatching before it could be undone; it runs to its summary"
                    ));
                }
                return;
            }
            Err(e) => failure = Some(e),
        }
    }
    if let Some(e) = failure {
        log.error(&format!(
            "🚫 Could not release the admission of interaction {id}: {e}"
        ));
    }
}

fn card_title(kind: RequestKind) -> &'static str {
    match kind {
        RequestKind::Preview => messages::PREVIEW_FAILED_TITLE,
        _ => messages::POST_FAILED_TITLE,
    }
}

fn not_started(kind: RequestKind) -> HttpReply {
    json(embeds::ephemeral_embed(&embeds::not_started_card(
        card_title(kind),
    )))
}

fn rate_limited_reply<L: Logger>(
    log: &L,
    user: &str,
    limit: i64,
    window: &str,
    retry_after_s: f64,
    unix: i64,
) -> HttpReply {
    log.info(&format!(
        "⏳ Rate limited {user} ({limit}/{window}), retry in {retry_after_s:.0}s"
    ));
    json(embeds::ephemeral_content(&messages::rate_limited(
        limit, window, unix,
    )))
}

/// F3: admission of `/jobbot post` and `/jobbot preview`.
async fn admit<R: Runtime>(
    ctx: &Ctx<R>,
    interaction: &Interaction,
    command: Command,
    received_ms: u64,
) -> InteractionReply {
    let (kind, reference) = match command {
        Command::Post { reference } => (RequestKind::Post, reference),
        Command::Preview { reference } => (RequestKind::Preview, reference),
        _ => {
            return InteractionReply::now(json(embeds::ephemeral_content(
                messages::UNKNOWN_COMMAND,
            )))
        }
    };
    let cmd = kind.as_str();
    // GUILD-1.
    let Some(guild_id) = interaction.guild() else {
        return InteractionReply::now(json(embeds::ephemeral_content(messages::RUN_IN_SERVER)));
    };
    // Guild allowlist (STR-N9).
    if let Some(allowed) = &ctx.config.guild_ids {
        let listed = snowflake::parse(guild_id).is_some_and(|g| allowed.contains(&g));
        if !listed {
            return InteractionReply::now(json(embeds::ephemeral_content(
                messages::GUILD_NOT_ENABLED,
            )));
        }
    }
    // TRUST-1.
    let user = interaction.invoker();
    let user_label = user.label();
    let user_id = snowflake::parse(&user.id).unwrap_or(0);
    let trusted = limits::is_trusted(
        user_id,
        interaction.permissions(),
        &ctx.config.trusted_user_ids,
    );
    let max_urls = limits::max_urls_for(trusted);
    let summary = reference::summary_line(&reference);
    let plan = reference::plan(&reference, max_urls);
    let now = ctx.timer.now_ms();
    // Blocked-user memo (m4).
    if !trusted {
        let memo = ctx.isolate.blocked.borrow().get(&user.id).cloned();
        if let Some(memo) = memo {
            if memo.until_ms > now {
                let left = (memo.until_ms - now) as f64 / 1000.0;
                return InteractionReply::now(rate_limited_reply(
                    &ctx.log,
                    &user_label,
                    memo.limit,
                    &memo.window,
                    left,
                    memo.unix,
                ));
            }
            ctx.isolate.blocked.borrow_mut().remove(&user.id);
        }
    }
    let t0 = snowflake::t0_ms(&interaction.id).unwrap_or(received_ms);
    let deadlines = Deadlines::new(t0);
    let request = AdmitRequest {
        id: interaction.id.clone(),
        kind,
        guild_id: guild_id.to_string(),
        user_id: user.id.clone(),
        app_id: interaction.application_id.clone(),
        token: interaction.token.clone(),
        created_ms: i64::try_from(t0).unwrap_or(i64::MAX),
        trusted,
        hour_limit: ctx.config.max_requests_per_hour,
        day_limit: ctx.config.max_requests_per_day,
        lanes: ctx.lanes(),
        sources_max: ctx.config.daily_sources_max,
        rows_max: ctx.config.daily_rows_max,
        pre_issues: plan.pre_issues(),
        sources: plan
            .sources
            .iter()
            .map(|s| SourceSpec {
                idx: s.idx,
                url: s.url.clone(),
                kind: s.kind.into(),
                host_key: s.host_key.clone(),
            })
            .collect(),
    };
    let timer_delay = delay_from_ms(deadlines.summary_at().saturating_sub(now));
    let work: Pin<Box<dyn Future<Output = Admission>>> = Box::pin(admit_and_enqueue::<R>(
        ctx.store.clone(),
        ctx.queues.clone(),
        request,
        timer_delay,
    ));
    let remaining = (received_ms + ADMISSION_DEADLINE_MS).saturating_sub(now);
    let deadline = ctx.timer.sleep(remaining);
    pin_mut!(deadline);
    let outcome = match select(work, deadline).await {
        Either::Left((outcome, _)) => outcome,
        Either::Right(((), work)) => {
            // The timer won (P11): answer now and undo the admission once it lands.
            ctx.log.warn(&format!(
                "⚠️ Interaction expired before defer in jobbot_{cmd}"
            ));
            let (store, timer, log) = (ctx.store.clone(), ctx.timer.clone(), ctx.log.clone());
            let id = interaction.id.clone();
            let user_id = user.id.clone();
            let continuation: Continuation = Box::pin(async move {
                let undo = match work.await {
                    Admission::Queued { .. }
                    | Admission::SendFailed { .. }
                    | Admission::StoreFailed(_) => Some(None),
                    Admission::Answer(AdmitResponse::AdmittedEmpty {
                        stamp_id: Some(stamp),
                        stamp_ms,
                    }) => Some(Some(LoneStamp {
                        id: stamp,
                        ms: stamp_ms,
                    })),
                    Admission::Answer(_) => None,
                };
                if let Some(stamp) = undo {
                    undo_admission::<R>(store, timer, log, id, user_id, stamp).await;
                }
            });
            return InteractionReply {
                reply: not_started(kind),
                continuation: Some(continuation),
            };
        }
    };
    let id = &interaction.id;
    let undo = || -> Continuation {
        Box::pin(undo_admission::<R>(
            ctx.store.clone(),
            ctx.timer.clone(),
            ctx.log.clone(),
            id.clone(),
            user.id.clone(),
            None,
        ))
    };
    let mut continuation = None;
    let reply = match outcome {
        Admission::Answer(AdmitResponse::Blocked {
            retry_after_s,
            window,
            limit,
        }) => {
            let unix = limits::retry_unix(now, retry_after_s);
            let until = now + (retry_after_s.max(0.0) * 1000.0).ceil() as u64;
            let mut memo = ctx.isolate.blocked.borrow_mut();
            memo.retain(|_, m| m.until_ms > now);
            memo.insert(
                user.id.clone(),
                BlockedMemo {
                    until_ms: until,
                    unix,
                    limit,
                    window: window.clone(),
                },
            );
            drop(memo);
            rate_limited_reply(&ctx.log, &user_label, limit, &window, retry_after_s, unix)
        }
        Admission::Answer(AdmitResponse::OverBudget { meter, reset_unix }) => {
            ctx.log
                .warn(&format!("📊 Daily capacity reached ({meter})"));
            json(embeds::ephemeral_content(&messages::daily_capacity(
                reset_unix,
            )))
        }
        Admission::Answer(AdmitResponse::Duplicate) => json(embeds::deferred()),
        Admission::Answer(AdmitResponse::AdmittedEmpty { .. }) => {
            ctx.log.info(&format!(
                "🎯 jobbot {cmd} by {user_label} (interaction {id}): {summary}"
            ));
            let mut issues = plan.pre_issues();
            issues.push(messages::NO_URLS.to_string());
            let what = match kind {
                RequestKind::Preview => "Job preview",
                _ => "Job parsing",
            };
            ctx.log.warn(&format!(
                "📝 {what} produced no results: {}",
                issues.join(" | ")
            ));
            json(embeds::ephemeral_embed(&embeds::no_jobs_card(
                card_title(kind),
                &issues,
            )))
        }
        Admission::Answer(AdmitResponse::Admitted { .. }) => json(embeds::deferred()),
        Admission::Queued { sources, .. } => {
            ctx.log.info(&format!(
                "🎯 jobbot {cmd} by {user_label} (interaction {id}): {summary}"
            ));
            ctx.log.info(&format!(
                "📥 Queued {sources} source(s) for interaction {id}"
            ));
            json(embeds::deferred())
        }
        Admission::SendFailed { error } => {
            ctx.log.error(&format!(
                "🚫 Could not queue the sources of interaction {id}: {error}"
            ));
            continuation = Some(undo());
            not_started(kind)
        }
        Admission::StoreFailed(e) => {
            ctx.log
                .error(&format!("🚫 Could not admit interaction {id}: {e}"));
            // The answer may have been lost after the admission was stored.
            continuation = Some(undo());
            not_started(kind)
        }
    };
    InteractionReply {
        reply,
        continuation,
    }
}
