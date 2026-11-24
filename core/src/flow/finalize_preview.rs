//! F7: finalizing a `preview` (spec §3.5): routing lines with the raw team (Q2), no posting,
//! no dedupe, one embed.

use super::delivery::{deliver, Report, Target};
use super::finalize_post::{chunk_jobs, close, collection_issues};
use super::{Ctx, Disposition, FlowError, Runtime};
use crate::discord_http::{channel_ids, DiscordClient, ATTEMPT_TIMEOUT_MS, MAX_ATTEMPTS};
use crate::embeds;
use crate::io::Logger;
use crate::jobs::JobPosting;
use crate::messages;
use crate::store_api::Plan;

/// External calls a preview finalize may make (channel list, PATCH and fallback).
pub const PREVIEW_BUDGET: u32 = 15;

/// Handles a preview plan (F7).
pub async fn run<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    lease_id: &str,
    plan: &Plan,
) -> Result<Disposition, FlowError> {
    let issues = collection_issues(plan);
    let client = DiscordClient::new(&ctx.discord, &ctx.timer, &ctx.log, PREVIEW_BUDGET);
    let target = Target {
        interaction_id: rid,
        app_id: &plan.request.app_id,
        token: &plan.request.token,
        created_ms: u64::try_from(plan.request.created_ms).unwrap_or(0),
    };
    if plan.jobs_found == 0 {
        if !issues.is_empty() {
            ctx.log.warn(&format!(
                "📝 Job preview produced no results: {}",
                issues.join(" | ")
            ));
        }
        let card = embeds::no_jobs_card(messages::PREVIEW_FAILED_TITLE, &issues);
        let delivered = deliver(
            &client,
            &ctx.timer,
            &ctx.log,
            target,
            &card,
            Report::Preview {
                jobs: 0,
                issues: issues.len(),
            },
            true,
        )
        .await;
        close(ctx, rid, lease_id, delivered).await?;
        return Ok(Disposition::Ack);
    }
    // Routing lookup: the guild's channels, else the verified cache rows (P12).
    let found: Vec<String> = match client
        .guild_channels(&plan.request.guild_id, MAX_ATTEMPTS, ATTEMPT_TIMEOUT_MS)
        .await
    {
        Ok(success) => channel_ids(&success.data),
        Err(_) => plan
            .channels
            .iter()
            .map(|row| row.channel_id.clone())
            .collect(),
    };
    let jobs = chunk_jobs(plan);
    let mut seqs: Vec<&u32> = jobs.keys().collect();
    seqs.sort_unstable();
    let lines: Vec<String> = seqs
        .into_iter()
        .filter_map(|seq| jobs.get(seq))
        .map(|(value, _)| {
            let job = JobPosting::from_dict(value);
            // The raw cleaned team, without `sanitize_team` (Q2).
            let target = match ctx.config.channel_for(&job.team) {
                Some(id) if found.iter().any(|f| *f == id.to_string()) => {
                    messages::channel_mention(&id.to_string())
                }
                Some(id) => messages::preview_channel_id(id),
                None => messages::preview_unmapped(&job.team),
            };
            let origin = if job.job_url.is_empty() {
                job.company_name.clone()
            } else {
                job.job_url.clone()
            };
            messages::preview_line(&job.job_title, &job.company_name, &target, &origin)
        })
        .collect();
    let jobs_found = plan.jobs_found as usize;
    let embed = embeds::preview_embed(&lines, jobs_found, &issues);
    ctx.log.info(&format!(
        "📚 jobbot preview result interaction {rid}: jobs={jobs_found} issues={}",
        issues.len()
    ));
    let delivered = deliver(
        &client,
        &ctx.timer,
        &ctx.log,
        target,
        &embed,
        Report::Preview {
            jobs: jobs_found,
            issues: issues.len(),
        },
        true,
    )
    .await;
    close(ctx, rid, lease_id, delivered).await?;
    Ok(Disposition::Ack)
}
