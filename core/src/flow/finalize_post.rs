//! F6: finalizing a `post` (design 2.5, 2.6, F6): the dispatch loop with one DO round trip per
//! job (commit the previous job, reserve this one), channel resolution with the 24 h cache,
//! the channel post with a nonce, continuations, poison jobs, give-up, then the summary. Also
//! the `probe` finalize (no Discord call) and the hand-over to F7 for previews.

use rustc_hash::FxHashMap;
use serde_json::Value;

use super::delivery::{deliver, Report, Target};
use super::{send_messages, settle, Ctx, Disposition, FlowError, MessageMeta, Runtime};
use crate::discord_http::{DiscordClient, DiscordError};
use crate::embeds;
use crate::history;
use crate::io::{Logger, Timer};
use crate::jobs::JobPosting;
use crate::messages;
use crate::queue_msg::{delay_from_ms, Message, VERSION};
use crate::snowflake;
use crate::store_api::{
    parse_outcomes, raw_strings, ChannelDelete, ChannelPut, ChannelRow, CloseRequest, DoneKind,
    GiveUp, Outcome, Plan, PlanRequest, PlanResponse, RequestKind, StepDone, StepRequest,
    StepReserve, StepResponse,
};
use crate::teams::sanitize_team;

/// Jobs per dispatch chunk.
pub const MAX_JOBS_PER_CHUNK: u32 = 36;
/// External calls per dispatch invocation (Free: 50).
pub const DISPATCH_BUDGET: u32 = 48;
/// Continue in a new message when fewer calls are left (one job: 10; final PATCH + fallback: 10).
pub const MIN_BUDGET_PER_JOB: u32 = 20;
/// Continue in a new message after this much wall time.
pub const MAX_CHUNK_MS: u64 = 10 * 60_000;
/// Give up after this many continuations without a post (STR-N13), counted by the Store for
/// every finalize of the request since its last post (`Plan::stalls`).
pub const MAX_STALLS: u8 = 5;
/// A cached channel is re-verified after this long.
pub const CHANNEL_TTL_MS: i64 = 24 * 3_600_000;
/// Longest busy wait before retrying a finalize.
pub const MAX_BUSY_RETRY_S: u32 = 60;

/// What a `finalize` message carries besides its request id.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FinalizeArgs<'a> {
    /// The lease of a continuation (`None`: the message id is the lease).
    pub lease: Option<&'a str>,
    /// The stall count a continuation carried. This version's continuations carry 0 when the
    /// Store counts the stalls, and a count only for an older Store; one sent by an older
    /// version still counts.
    pub stalls: u8,
}

/// Handles a `finalize` message (F6 step 1, then F6, F7 or the probe finalize).
pub async fn run<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    args: FinalizeArgs<'_>,
    meta: &MessageMeta,
) -> Disposition {
    let result = run_inner(ctx, rid, args, meta).await;
    settle(&ctx.log, "finalize", rid, result)
}

async fn run_inner<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    args: FinalizeArgs<'_>,
    meta: &MessageMeta,
) -> Result<Disposition, FlowError> {
    let started = ctx.timer.now_ms();
    let lease_id = args.lease.unwrap_or(&meta.id).to_string();
    let answer = ctx
        .store()
        .plan(&PlanRequest {
            rid: rid.to_string(),
            lease_id: lease_id.clone(),
            max_jobs: MAX_JOBS_PER_CHUNK,
            one_copy: true,
        })
        .await?;
    let plan = match answer {
        PlanResponse::Closed | PlanResponse::NotReady => return Ok(Disposition::Ack),
        PlanResponse::Busy { covered: true, .. } => {
            // A busy copy (or a continuation whose handover was taken back or taken over), and
            // the request's waiting copy is due to look at it again (the Store keeps one chain
            // of copies per request): another copy would only add a chain of deliveries.
            ctx.log.debug(&format!(
                "⏳ Request {rid} is being finalized elsewhere; another waiting copy checks again"
            ));
            return Ok(Disposition::Ack);
        }
        PlanResponse::Busy {
            retry_in_s, lease, ..
        } => {
            // Another finalize (or the interim message) holds the lease. Look again later in a
            // new message: retrying this one would count toward the queue's `max_retries`, so a
            // long dispatch would dead-letter it and the DLQ would close the request under the
            // live holder. The copy carries the lease the Store minted with this answer: a
            // lease id stays with one message (this message's redelivery gets another one, so
            // two copies never dispatch side by side under one id), and the copy's dead letter
            // names the lease it dispatched under even when Queues gives it a new message id.
            // An older Store mints none: the copy's own message id is then its lease. The copy
            // carries no stall count, as a dead letter's retry does: the Store counts the stalls
            // of every finalize of the request, and the finalize that holds the lease meanwhile
            // may post jobs, so the count this message carried could be stale once the copy
            // takes over.
            let delay_s = retry_in_s.clamp(1, MAX_BUSY_RETRY_S);
            ctx.log.debug(&format!(
                "⏳ Request {rid} is being finalized elsewhere; checking again in {delay_s}s"
            ));
            let again = Message::Finalize {
                v: VERSION,
                rid: rid.to_string(),
                lease,
                stalls: 0,
            };
            send_messages(&ctx.queues, &[(again, delay_s)]).await?;
            return Ok(Disposition::Ack);
        }
        PlanResponse::Ok(plan) => plan,
    };
    // The stalls of the dispatch: the Store's count, which every finalize of the request adds
    // to and reads (a busy copy, a dead letter's retry or a timer's finalize takes over from a
    // continuation without starting the count again), or the count a continuation of an older
    // version carried. An older Store sends none: the count travels in the messages then.
    let stalls = Stalls {
        count: args.stalls.max(plan.stalls.unwrap_or(0)),
        in_store: plan.stalls.is_some(),
    };
    match plan.request.kind {
        RequestKind::Preview => super::finalize_preview::run(ctx, rid, &lease_id, &plan).await,
        RequestKind::Probe => {
            let issues = collection_issues(&plan);
            ctx.log.info(&format!(
                "📚 probe {rid}: jobs={} issues={}",
                plan.jobs_found,
                issues.len()
            ));
            close(ctx, rid, &lease_id, false).await?;
            Ok(Disposition::Ack)
        }
        RequestKind::Post => dispatch(ctx, rid, &lease_id, stalls, &plan, started).await,
    }
}

/// F6 step 2: the issues found while collecting, in order.
pub fn collection_issues(plan: &Plan) -> Vec<String> {
    let mut issues = raw_strings(&plan.request.pre_issues);
    for s in &plan.sources {
        issues.extend(raw_strings(&s.issues));
    }
    if plan.request.kind != RequestKind::Preview {
        if plan.sources.iter().any(|s| s.retryable) {
            issues.push(messages::OPENAI_UNAVAILABLE.to_string());
        }
        if plan.jobs_found > plan.jobs_total {
            issues.push(messages::request_job_cap(
                plan.jobs_total as usize,
                (plan.jobs_found - plan.jobs_total) as usize,
            ));
        }
    }
    issues
}

/// The jobs of a plan's chunk by seq, with the URL of their source.
pub fn chunk_jobs(plan: &Plan) -> FxHashMap<u32, (Value, String)> {
    let urls: FxHashMap<u32, &str> = plan
        .sources
        .iter()
        .map(|s| (s.idx, s.url.as_str()))
        .collect();
    let mut out = FxHashMap::default();
    for part in &plan.chunk {
        let jobs: Vec<Value> = serde_json::from_str(part.jobs.get()).unwrap_or_default();
        let url = urls.get(&part.source_idx).copied().unwrap_or("");
        for (i, job) in jobs.into_iter().enumerate() {
            let seq = part.first_seq + u32::try_from(i).unwrap_or(u32::MAX - part.first_seq);
            out.insert(seq, (job, url.to_string()));
        }
    }
    out
}

/// The URL of the source that holds job `seq` (seqs follow `(idx, n)` over done sources).
pub fn source_url_of(plan: &Plan, seq: u32) -> &str {
    let mut first = 0u32;
    for s in plan.sources.iter().filter(|s| s.status == "done") {
        let end = first.saturating_add(s.job_count);
        if seq >= first && seq < end {
            return &s.url;
        }
        first = end;
    }
    ""
}

pub(super) async fn close<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    lease_id: &str,
    delivered: bool,
) -> Result<(), FlowError> {
    ctx.store()
        .close(&CloseRequest {
            rid: rid.to_string(),
            lease_id: lease_id.to_string(),
            delivered,
        })
        .await?;
    Ok(())
}

fn target<'a>(rid: &'a str, plan: &'a Plan) -> Target<'a> {
    Target {
        interaction_id: rid,
        app_id: &plan.request.app_id,
        token: &plan.request.token,
        created_ms: u64::try_from(plan.request.created_ms).unwrap_or(0),
    }
}

/// The stalls of a dispatch (F6 step 4).
#[derive(Debug, Clone, Copy)]
struct Stalls {
    /// Continuations without a post so far: give up at [`MAX_STALLS`].
    count: u8,
    /// The Store counts them (`/step {stall}`), so a continuation carries none.
    in_store: bool,
}

/// How a job ended inside this invocation.
enum JobEnd {
    /// The job's outcome, to send with the next step.
    Outcome(StepDone),
    /// Skip the job (`already`).
    Skip,
    /// Another finalize owns the request.
    LeaseLost,
    /// Stop here and continue later (a long 429, or the call budget): the job keeps its
    /// reservation.
    Continue { delay_s: u32, rate_limited: bool },
}

/// A resolved team channel.
#[derive(Debug, Clone)]
struct Channel {
    id: String,
    name: String,
}

/// A team's channel lookup, remembered for the rest of the invocation.
#[derive(Debug, Clone)]
enum Lookup {
    Found(Channel),
    /// A failure that another call would repeat: no configured id, 404, 403, or a channel of
    /// another guild. Each later job of the team logs `warning` again, as Python's per-job
    /// lookup does, without another call. Transient failures (5xx, 429, network) are not
    /// remembered: the next job looks the channel up again.
    Failed {
        warning: Option<String>,
    },
}

struct Dispatch<'c, 'd, R: Runtime> {
    ctx: &'c Ctx<R>,
    rid: &'c str,
    lease_id: &'c str,
    plan: &'c Plan,
    guild_id: &'c str,
    client: DiscordClient<'d, R::Discord, R::Timer, R::Log>,
    /// Channel lookups of this invocation, by routed team.
    resolved: FxHashMap<String, Lookup>,
    /// Outcomes produced in this invocation.
    outcomes: Vec<Outcome>,
    posted_any: bool,
}

impl<'c, 'd, R: Runtime> Dispatch<'c, 'd, R> {
    async fn step(&mut self, request: StepRequest) -> Result<StepResponse, FlowError> {
        if let Some(done) = &request.done {
            self.outcomes.push(Outcome {
                s: done.seq,
                p: u8::from(done.kind == DoneKind::Posted),
                l: done.line.clone(),
            });
        }
        let answer = self.ctx.store().step(&request).await?;
        if answer == StepResponse::LeaseLost && request.done.is_some() {
            self.outcomes.pop();
        }
        Ok(answer)
    }

    fn step_request(&self) -> StepRequest {
        StepRequest {
            rid: self.rid.to_string(),
            lease_id: self.lease_id.to_string(),
            ..StepRequest::default()
        }
    }

    /// F6 step 5.4: the channel of a routed team (`None` after the warnings and STR-13).
    async fn channel(&mut self, team_key: &str) -> Result<Option<Channel>, DiscordError> {
        let ctx = self.ctx;
        let log = &ctx.log;
        match self.resolved.get(team_key) {
            Some(Lookup::Found(channel)) => return Ok(Some(channel.clone())),
            Some(Lookup::Failed { warning }) => {
                if let Some(line) = warning {
                    log.warn(line);
                }
                return Ok(None);
            }
            None => {}
        }
        let gid = self.guild_id;
        let Some(configured) = ctx.config.channel_for(team_key) else {
            self.resolved
                .insert(team_key.to_string(), Lookup::Failed { warning: None });
            return Ok(None);
        };
        let configured = configured.to_string();
        let now = i64::try_from(self.ctx.timer.now_ms()).unwrap_or(i64::MAX);
        if let Some(row) = self.plan.channels.iter().find(|r: &&ChannelRow| {
            r.team == team_key && r.channel_id == configured && r.verified_ms > now - CHANNEL_TTL_MS
        }) {
            let channel = Channel {
                id: row.channel_id.clone(),
                name: row.name.clone(),
            };
            self.resolved
                .insert(team_key.to_string(), Lookup::Found(channel.clone()));
            return Ok(Some(channel));
        }
        let failed = match self.client.get_channel(&configured).await {
            Ok(success) => {
                let value = success.parse::<Value>().unwrap_or(Value::Null);
                let guild_of = value.get("guild_id").and_then(Value::as_str);
                if guild_of == Some(gid) {
                    let name = value
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&configured)
                        .to_string();
                    if let Err(e) = self
                        .ctx
                        .store()
                        .channel_put(&ChannelPut {
                            guild_id: gid.to_string(),
                            team: team_key.to_string(),
                            channel_id: configured.clone(),
                            name: name.clone(),
                        })
                        .await
                    {
                        log.warn(&format!("⚠️ Could not cache channel {configured}: {e}"));
                    }
                    log.info(&format!(
                        "📌 Cached channel #{name} for team {team_key} in guild {gid}"
                    ));
                    let channel = Channel {
                        id: configured.clone(),
                        name,
                    };
                    self.resolved
                        .insert(team_key.to_string(), Lookup::Found(channel.clone()));
                    return Ok(Some(channel));
                }
                format!(
                    "⚠️ Channel id {configured} configured for team {team_key} belongs to a different guild"
                )
            }
            Err(e @ (DiscordError::RateLimited { .. } | DiscordError::Budget)) => return Err(e),
            Err(DiscordError::Http(e)) if e.status == 404 => format!(
                "⚠️ Channel id {configured} for team {team_key} not found in guild {gid}"
            ),
            Err(DiscordError::Http(e)) if e.status == 403 => format!(
                "⚠️ Missing permissions to fetch channel {configured} for team {team_key} in guild {gid}"
            ),
            Err(e) => {
                // Transient (5xx, a short 429 that kept coming, network) or unexpected: the next
                // job of this team tries again, as Python's per-job lookup does.
                log.warn(&format!(
                    "⚠️ Failed HTTP fetch for channel {configured} team {team_key} in guild {gid}: {e}"
                ));
                return Ok(None);
            }
        };
        log.warn(&failed);
        self.resolved.insert(
            team_key.to_string(),
            Lookup::Failed {
                warning: Some(failed),
            },
        );
        Ok(None)
    }

    /// One job (F6 step 5.2-5.6).
    async fn job(
        &mut self,
        seq: u32,
        job_value: &Value,
        pending: Option<StepDone>,
    ) -> Result<JobEnd, FlowError> {
        let gid = self.guild_id;
        let ctx = self.ctx;
        let log = &ctx.log;
        let job = JobPosting::from_dict(job_value);
        let origin = if !job.job_url.is_empty() {
            job.job_url.clone()
        } else {
            job.source_url.clone().unwrap_or_default()
        };
        let team_key = sanitize_team(&job.team);
        let keys = history::lookup_keys(&job);
        let mut request = self.step_request();
        request.done = pending;
        request.reserve = Some(StepReserve {
            seq,
            keys: keys.clone(),
        });
        let reserve = match self.step(request).await? {
            StepResponse::LeaseLost => return Ok(JobEnd::LeaseLost),
            StepResponse::Ok { reserve, .. } => reserve.unwrap_or_default(),
        };
        if reserve.already {
            return Ok(JobEnd::Skip);
        }
        if reserve.duplicate {
            log.info(&format!(
                "🔁 Duplicate job ignored: '{}' origin={} guild={gid}",
                job.job_title,
                if origin.is_empty() {
                    "unknown"
                } else {
                    origin.as_str()
                }
            ));
            return Ok(JobEnd::Outcome(StepDone {
                seq,
                kind: DoneKind::Issue,
                key: None,
                line: messages::duplicate(&job.job_title, &origin),
            }));
        }
        let key = keys.first().cloned();
        // A job not posted releases its reservation (an identical later job may post), unless
        // the reservation came from an earlier delivery that died before its commit: that one
        // may have posted the job, so the reservation stays and keeps other requests from
        // posting it again while it is fresh.
        let not_posted = |line: String| StepDone {
            seq,
            kind: if key.is_some() && !reserve.own {
                DoneKind::Abort
            } else {
                DoneKind::Issue
            },
            key: key.clone(),
            line,
        };
        let channel = match self.channel(team_key).await {
            Ok(c) => c,
            Err(DiscordError::RateLimited { retry_after_s, .. }) => {
                return Ok(JobEnd::Continue {
                    delay_s: delay_from_ms((retry_after_s.max(0.0) * 1000.0).ceil() as u64),
                    rate_limited: true,
                })
            }
            Err(_) => {
                return Ok(JobEnd::Continue {
                    delay_s: 0,
                    rate_limited: false,
                })
            }
        };
        let Some(channel) = channel else {
            log.warn(&format!(
                "🏷️ Missing channel for team {team_key} in guild {gid}"
            ));
            return Ok(JobEnd::Outcome(not_posted(messages::no_channel(
                team_key, &origin,
            ))));
        };
        let embed = embeds::job_embed(&job);
        let nonce = snowflake::nonce(self.rid, seq);
        match self
            .client
            .post_message(&channel.id, embeds::channel_post(&embed, &nonce))
            .await
        {
            Ok(_) => {
                self.posted_any = true;
                log.info(&format!(
                    "📤 Posted '{}' to #{} in guild {gid}",
                    job.job_title, channel.name
                ));
                Ok(JobEnd::Outcome(StepDone {
                    seq,
                    kind: DoneKind::Posted,
                    key,
                    line: messages::summary_line(&job.job_title, &job.company_name, &channel.id),
                }))
            }
            Err(DiscordError::RateLimited { retry_after_s, .. }) => Ok(JobEnd::Continue {
                delay_s: delay_from_ms((retry_after_s.max(0.0) * 1000.0).ceil() as u64),
                rate_limited: true,
            }),
            Err(DiscordError::Budget) => Ok(JobEnd::Continue {
                delay_s: 0,
                rate_limited: false,
            }),
            Err(e) => {
                log.error(&format!(
                    "🚫 Failed to post '{}' to #{} in guild {gid}: {e}",
                    job.job_title, channel.name
                ));
                if matches!(e.status(), Some(403 | 404)) {
                    if let Err(err) = self
                        .ctx
                        .store()
                        .channel_delete(&ChannelDelete {
                            guild_id: gid.to_string(),
                            team: team_key.to_string(),
                        })
                        .await
                    {
                        log.warn(&format!(
                            "⚠️ Could not drop cached channel {}: {err}",
                            channel.id
                        ));
                    }
                }
                Ok(JobEnd::Outcome(not_posted(messages::post_failed(
                    &job.job_title,
                    &channel.name,
                    &e.to_string(),
                ))))
            }
        }
    }

    /// The outcome of job `seq` when the dispatch gives up there after a delivery died at it
    /// (`Plan::died_at_cursor`): the job may be in its channel, so it keeps its reservation
    /// (`issue`) and the summary names it (STR-N13b). `None` for a job without a configured
    /// channel, which no delivery could have posted.
    fn unconfirmed(&self, jobs: &FxHashMap<u32, (Value, String)>, seq: u32) -> Option<StepDone> {
        let (job_value, _) = jobs.get(&seq)?;
        let job = JobPosting::from_dict(job_value);
        let team_key = sanitize_team(&job.team);
        let configured = self.ctx.config.channel_for(team_key)?.to_string();
        let name = self
            .plan
            .channels
            .iter()
            .find(|r| r.team == team_key && r.channel_id == configured)
            .map_or(configured.clone(), |r| r.name.clone());
        Some(StepDone {
            seq,
            kind: DoneKind::Issue,
            key: None,
            line: messages::rate_limited_job(&job.job_title, &name),
        })
    }

    /// Ends this chunk and hands the request over to a continuation message.
    ///
    /// The flush step also replaces the lease with a fresh id that only the continuation
    /// carries. Sharing this message's lease instead would let both dispatch side by side when
    /// this message is delivered again after the continuation left (a lost ack, a send that
    /// reported an error after succeeding, an invocation killed after the send).
    ///
    /// When the continuation may not exist (the send failed, the step's answer was lost, or the
    /// invocation dies here), this message's redelivery takes the lease back at its `/plan`:
    /// the Store recorded it as the previous holder and lets it resume at once while the
    /// continuation has not started. A continuation that did go out then waits behind it; one
    /// that started first keeps the lease, and the redelivery waits for it.
    ///
    /// `stall` (the chunk posted nothing) counts one more stall in the Store, one per rate-limit
    /// window (the continuation's wait, `delay_s`), and `stalls` is the count the continuation
    /// carries (0 when the Store counts). A continuation that waits for Discord's rate limit
    /// (`rate_limited`) is logged at INFO with its wait and the stalls counted so far, so that a
    /// dispatch waiting out a long `retry_after` is not silent; `rate_limited` is the count to
    /// show when the Store does not answer one (an older Store).
    async fn continue_later(
        &mut self,
        pending: Option<StepDone>,
        stalls: u8,
        stall: bool,
        delay_s: u32,
        rate_limited: Option<u8>,
    ) -> Result<Disposition, FlowError> {
        let mut request = self.step_request();
        request.done = pending;
        request.flush = true;
        request.handover = true;
        request.stall = stall;
        if stall {
            request.wait_s = delay_s;
        }
        let (lease, counted) = match self.step(request).await? {
            StepResponse::LeaseLost => return Ok(Disposition::Ack),
            // A Store from before handovers keeps the lease, which the continuation then shares.
            StepResponse::Ok {
                lease,
                stalls: counted,
                ..
            } => (lease.unwrap_or_else(|| self.lease_id.to_string()), counted),
        };
        let message = Message::Finalize {
            v: VERSION,
            rid: self.rid.to_string(),
            lease: Some(lease),
            stalls,
        };
        send_messages(&self.ctx.queues, &[(message, delay_s)]).await?;
        if let Some(estimate) = rate_limited {
            let n = if stall {
                counted.unwrap_or(estimate)
            } else {
                0
            };
            self.ctx.log.info(&format!(
                "⏳ Request {} waits {delay_s}s for Discord's rate limit ({n}/{MAX_STALLS})",
                self.rid
            ));
        }
        Ok(Disposition::Ack)
    }
}

async fn dispatch<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    lease_id: &str,
    stalls: Stalls,
    plan: &Plan,
    started: u64,
) -> Result<Disposition, FlowError> {
    let collected = collection_issues(plan);
    let client = DiscordClient::new(&ctx.discord, &ctx.timer, &ctx.log, DISPATCH_BUDGET);
    if plan.jobs_total == 0 {
        if !collected.is_empty() {
            ctx.log.warn(&format!(
                "📝 Job parsing produced no results: {}",
                collected.join(" | ")
            ));
        }
        let card = embeds::no_jobs_card(messages::POST_FAILED_TITLE, &collected);
        let delivered = deliver(
            &client,
            &ctx.timer,
            &ctx.log,
            target(rid, plan),
            &card,
            Report::Summary {
                posted: 0,
                issues: collected.len(),
            },
            true,
        )
        .await;
        close(ctx, rid, lease_id, delivered).await?;
        return Ok(Disposition::Ack);
    }
    let mut d = Dispatch {
        ctx,
        rid,
        lease_id,
        plan,
        guild_id: &plan.request.guild_id,
        client,
        resolved: FxHashMap::default(),
        outcomes: Vec::new(),
        posted_any: false,
    };
    let jobs = chunk_jobs(plan);
    if stalls.count >= MAX_STALLS {
        let mut left = plan.jobs_total.saturating_sub(plan.cursor) as usize;
        let mut request = d.step_request();
        // A delivery died at the job at the cursor, maybe after posting it: that job is named
        // and keeps its reservation; the give-up line counts the others.
        if plan.died_at_cursor {
            if let Some(done) = d.unconfirmed(&jobs, plan.cursor) {
                request.done = Some(done);
                left = left.saturating_sub(1);
            }
        }
        let rest_from = plan.cursor + u32::from(request.done.is_some());
        if left > 0 {
            request.give_up = Some(GiveUp {
                line: messages::rate_limited_give_up(left),
            });
        }
        request.flush = true;
        request.outcomes = true;
        let recorded = match d.step(request).await? {
            StepResponse::LeaseLost => return Ok(Disposition::Ack),
            StepResponse::Ok { outcomes, .. } => outcomes,
        };
        if recorded.is_none() && left > 0 {
            d.outcomes.push(Outcome {
                s: rest_from,
                p: 0,
                l: messages::rate_limited_give_up(left),
            });
        }
        return summarize(d, collected, recorded).await;
    }
    let mut pending: Option<StepDone> = None;
    for seq in plan.cursor..plan.jobs_total {
        let handled = seq - plan.cursor;
        if handled > 0 {
            let elapsed = ctx.timer.now_ms().saturating_sub(started);
            if d.client.remaining_budget() < MIN_BUDGET_PER_JOB
                || handled >= MAX_JOBS_PER_CHUNK
                || elapsed >= MAX_CHUNK_MS
            {
                return d.continue_later(pending.take(), 0, false, 0, None).await;
            }
        }
        if plan.poison_seq == Some(seq) {
            if let Some(done) = pending.take() {
                let mut request = d.step_request();
                request.done = Some(done);
                if d.step(request).await? == StepResponse::LeaseLost {
                    return Ok(Disposition::Ack);
                }
            }
            ctx.log.error(&format!(
                "🧨 Skipped job {seq} of request {rid} after 2 crashed deliveries"
            ));
            let url = jobs.get(&seq).map(|(_, u)| u.as_str()).unwrap_or("");
            let mut request = d.step_request();
            request.done = Some(StepDone {
                seq,
                kind: DoneKind::Issue,
                key: None,
                line: messages::poison_job(url),
            });
            if d.step(request).await? == StepResponse::LeaseLost {
                return Ok(Disposition::Ack);
            }
            continue;
        }
        let Some((job_value, _)) = jobs.get(&seq) else {
            // The chunk does not hold this seq (an inconsistent row): report the job like a
            // poison job rather than looping on continuations.
            let mut request = d.step_request();
            request.done = pending.take();
            if request.done.is_some() && d.step(request).await? == StepResponse::LeaseLost {
                return Ok(Disposition::Ack);
            }
            ctx.log.error(&format!(
                "🧨 Skipped job {seq} of request {rid}: it is missing from its source"
            ));
            let mut request = d.step_request();
            request.done = Some(StepDone {
                seq,
                kind: DoneKind::Issue,
                key: None,
                line: messages::poison_job(source_url_of(plan, seq)),
            });
            if d.step(request).await? == StepResponse::LeaseLost {
                return Ok(Disposition::Ack);
            }
            continue;
        };
        match d.job(seq, job_value, pending.take()).await? {
            JobEnd::Outcome(done) => pending = Some(done),
            JobEnd::Skip => {}
            JobEnd::LeaseLost => return Ok(Disposition::Ack),
            JobEnd::Continue {
                delay_s,
                rate_limited,
            } => {
                // A chunk that posted nothing is a stall. The Store counts it; for an older
                // Store, the continuation carries the count.
                let stall = !d.posted_any;
                let carried = if stall && !stalls.in_store {
                    stalls.count.saturating_add(1)
                } else {
                    0
                };
                let shown = rate_limited.then(|| stalls.count.saturating_add(1));
                // The previous outcome went with this job's reservation; this job keeps its
                // reservation, which the continuation reuses.
                return d.continue_later(None, carried, stall, delay_s, shown).await;
            }
        }
    }
    let mut request = d.step_request();
    request.done = pending.take();
    request.flush = true;
    request.outcomes = true;
    let recorded = match d.step(request).await? {
        StepResponse::LeaseLost => return Ok(Disposition::Ack),
        StepResponse::Ok { outcomes, .. } => outcomes,
    };
    summarize(d, collected, recorded).await
}

/// F6 step 6: the summary from every outcome, delivered, then the request is closed.
///
/// `recorded` is every outcome line the Store holds, read by the final step, so the summary
/// also lists a job that another delivery committed after this one planned (this one skipped it
/// as `already`). Only a Store from before that answer leaves it `None`: the plan's lines and
/// this invocation's are used then.
async fn summarize<R: Runtime>(
    d: Dispatch<'_, '_, R>,
    collected: Vec<String>,
    recorded: Option<String>,
) -> Result<Disposition, FlowError> {
    let ctx = d.ctx;
    let plan = d.plan;
    let rid = d.rid;
    let mut outcomes = match recorded {
        Some(lines) => parse_outcomes(&lines),
        None => {
            let mut outcomes = parse_outcomes(&plan.outcomes);
            outcomes.extend(d.outcomes.iter().cloned());
            outcomes
        }
    };
    outcomes.sort_by_key(|o| o.s);
    outcomes.dedup_by_key(|o| o.s);
    let posted: Vec<String> = outcomes
        .iter()
        .filter(|o| o.p == 1)
        .map(|o| o.l.clone())
        .collect();
    let mut issues = collected;
    issues.extend(outcomes.iter().filter(|o| o.p == 0).map(|o| o.l.clone()));
    ctx.log.info(&format!(
        "📚 jobbot post result interaction {rid}: posted={} issues={}",
        posted.len(),
        issues.len()
    ));
    let embed = embeds::summary_embed(&posted, &issues);
    let delivered = deliver(
        &d.client,
        &ctx.timer,
        &ctx.log,
        target(rid, plan),
        &embed,
        Report::Summary {
            posted: posted.len(),
            issues: issues.len(),
        },
        true,
    )
    .await;
    close(ctx, rid, d.lease_id, delivered).await?;
    Ok(Disposition::Ack)
}
