//! F9: the summary-stage (T0 + 13 min) and hard-stage (T0 + 2 h) timers (design 2.6).

use super::delivery::{deliver, Report, Target};
use super::{send_messages, settle, Ctx, Disposition, FlowError, MessageMeta, Runtime};
use crate::discord_http::DiscordClient;
use crate::embeds;
use crate::io::{Logger, Timer};
use crate::queue_msg::{delay_from_ms, Message, TimerStage};
use crate::store_api::{InterimDone, RequestKind, TimerRequest, TimerResponse};

/// External calls an interim delivery may make (PATCH and its fallback).
pub const INTERIM_BUDGET: u32 = 10;

fn hard_delay(hard_at: i64, now: u64) -> u32 {
    let hard_at = u64::try_from(hard_at).unwrap_or(0);
    delay_from_ms(hard_at.saturating_sub(now))
}

/// Handles a `timer` message.
pub async fn run<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    stage: TimerStage,
    meta: &MessageMeta,
) -> Disposition {
    let result = run_inner(ctx, rid, stage, meta).await;
    settle(&ctx.log, "timer", rid, result)
}

async fn run_inner<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    stage: TimerStage,
    meta: &MessageMeta,
) -> Result<Disposition, FlowError> {
    let holder = format!("timer:{}", meta.id);
    let store = ctx.store();
    let answer = store
        .timer(&TimerRequest {
            rid: rid.to_string(),
            stage,
            holder: holder.clone(),
            jobs_max: ctx.jobs_max(),
        })
        .await?;
    match answer {
        TimerResponse::None => Ok(Disposition::Ack),
        TimerResponse::Finalize { abandoned } => {
            send_messages(&ctx.queues, &[(Message::finalize(rid), 0)]).await?;
            if abandoned > 0 {
                ctx.log.warn(&format!(
                    "⏰ Request {rid}: {abandoned} source(s) did not finish by the {} deadline",
                    stage.as_str()
                ));
            }
            Ok(Disposition::Ack)
        }
        TimerResponse::ScheduleHard { hard_at } => {
            let delay = hard_delay(hard_at, ctx.timer.now_ms());
            send_messages(
                &ctx.queues,
                &[(Message::timer(rid, TimerStage::Hard), delay)],
            )
            .await?;
            Ok(Disposition::Ack)
        }
        TimerResponse::Interim {
            kind,
            app_id,
            token,
            created_ms,
            sources_ended,
            sources_total,
            hard_at,
        } => {
            ctx.log.warn(&format!(
                "⏰ Request {rid} still collecting at 13 min: {sources_ended}/{sources_total} source(s) done"
            ));
            if kind == RequestKind::Post {
                let client = DiscordClient::new(&ctx.discord, &ctx.timer, &ctx.log, INTERIM_BUDGET);
                let pending =
                    usize::try_from(sources_total.saturating_sub(sources_ended)).unwrap_or(0);
                let total = usize::try_from(sources_total).unwrap_or(0);
                let embed = embeds::interim_embed(pending, total);
                deliver(
                    &client,
                    &ctx.timer,
                    &ctx.log,
                    Target {
                        interaction_id: rid,
                        app_id: &app_id,
                        token: &token,
                        created_ms: u64::try_from(created_ms).unwrap_or(0),
                    },
                    &embed,
                    Report::Interim,
                    false,
                )
                .await;
            }
            let done = store
                .interim_done(&InterimDone {
                    rid: rid.to_string(),
                    holder,
                })
                .await?;
            let delay = hard_delay(hard_at, ctx.timer.now_ms());
            let mut messages = vec![(Message::timer(rid, TimerStage::Hard), delay)];
            if done.finalize {
                messages.push((Message::finalize(rid), 0));
            }
            send_messages(&ctx.queues, &messages).await?;
            Ok(Disposition::Ack)
        }
    }
}
