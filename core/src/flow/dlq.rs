//! F10: dead letters (`lacommu-dlq`). A dead source ends with STR-N3; a dead finalize gets one
//! more try, and the next one with no progress of the dispatch in between closes the request
//! without a summary (the Store spares, uncounted, a dead finalize that does not hold the lease
//! while another id holds a live one); a dead timer's stage still runs, without the interim
//! message. Every message is acked (transient DO errors get the queue's 2 retries).

use super::fetch_phase::finish_without_jobs;
use super::{send_messages, settle, Ctx, Disposition, FlowError, MessageMeta, Runtime};
use crate::io::{Logger, Timer};
use crate::messages;
use crate::queue_msg::{delay_from_ms, Message, TimerStage, VERSION};
use crate::store_api::DlqRequest;

/// Deliveries a message gets on its own queue before it is dead-lettered: `max_retries` (4 on
/// `lacommu-sources`, `lacommu-dispatch` and `lacommu-timers` in `wrangler.jsonc`) + 1. The DLQ
/// delivery's own `attempts` restarts at 1, so the log line uses this count.
pub const ORIGIN_DELIVERIES: u32 = 5;

/// Handles one dead-lettered body.
pub async fn run<R: Runtime>(ctx: &Ctx<R>, body: &str, meta: &MessageMeta) -> Disposition {
    let message = match Message::decode(body) {
        Ok(m) => m,
        Err(_) => {
            ctx.log.error(&format!(
                "🪦 Dead-lettered an unreadable message after {ORIGIN_DELIVERIES} deliveries (DLQ attempt {})",
                meta.attempts
            ));
            return Disposition::Ack;
        }
    };
    let rid = message.rid().unwrap_or("-").to_string();
    ctx.log.error(&format!(
        "🪦 Dead-lettered {} for request {rid} after {ORIGIN_DELIVERIES} deliveries",
        message.kind()
    ));
    let result = run_inner(ctx, message, meta).await;
    settle(&ctx.log, "dead letter", &rid, result)
}

async fn run_inner<R: Runtime>(
    ctx: &Ctx<R>,
    message: Message,
    meta: &MessageMeta,
) -> Result<Disposition, FlowError> {
    match message {
        Message::Fetch {
            rid,
            idx,
            url,
            probe,
            ..
        }
        | Message::Parse {
            rid,
            idx,
            url,
            probe,
            ..
        } => {
            finish_without_jobs(
                ctx,
                &rid,
                idx,
                vec![messages::internal_error(&url)],
                false,
                probe.as_ref(),
            )
            .await
        }
        Message::Finalize { rid, lease, .. } => {
            let answer = ctx
                .store()
                .dlq(&DlqRequest {
                    rid: rid.clone(),
                    t: "finalize".to_string(),
                    lease,
                    own_id: Some(meta.id.clone()),
                    stage: None,
                    jobs_max: ctx.jobs_max(),
                })
                .await?;
            if answer.action == "finalize" {
                // The retry carries the lease the Store minted for it (none from an older
                // Store), so its own dead letter names the lease it dispatched under.
                let retry = Message::Finalize {
                    v: VERSION,
                    rid: rid.clone(),
                    lease: answer.lease,
                    stalls: 0,
                };
                send_messages(&ctx.queues, &[(retry, 0)]).await?;
            } else if answer.gave_up {
                ctx.log.error(&format!("🪦 Gave up on request {rid}"));
            }
            Ok(Disposition::Ack)
        }
        Message::Timer { rid, stage, .. } => {
            // The stage still has to happen (a lost source would otherwise keep the request
            // collecting until the GC); the interim message is skipped.
            let answer = ctx
                .store()
                .dlq(&DlqRequest {
                    rid: rid.clone(),
                    t: "timer".to_string(),
                    lease: None,
                    own_id: Some(meta.id.clone()),
                    stage: Some(stage),
                    jobs_max: ctx.jobs_max(),
                })
                .await?;
            match (answer.action.as_str(), answer.hard_at) {
                ("finalize", _) => {
                    send_messages(&ctx.queues, &[(Message::finalize(&rid), 0)]).await?;
                    if answer.abandoned > 0 {
                        ctx.log.warn(&format!(
                            "⏰ Request {rid}: {} source(s) did not finish by the {} deadline",
                            answer.abandoned,
                            stage.as_str()
                        ));
                    }
                }
                ("schedule_hard", Some(hard_at)) => {
                    let hard_at = u64::try_from(hard_at).unwrap_or(0);
                    let delay = delay_from_ms(hard_at.saturating_sub(ctx.timer.now_ms()));
                    send_messages(
                        &ctx.queues,
                        &[(Message::timer(&rid, TimerStage::Hard), delay)],
                    )
                    .await?;
                }
                _ => {}
            }
            Ok(Disposition::Ack)
        }
        Message::CpuProbe { .. } => Ok(Disposition::Ack),
    }
}
