//! Request and response types of the Store DO (design 2.3), shared by the DO (`core::store`)
//! and its typed client ([`StoreClient`] over the `StoreApi` port). Optional fields default and
//! unknown fields are ignored, so a consumer and the DO can differ by one release.
//!
//! Additive fields beyond design 2.3: `lanes` and `jobs_max` on the calls that can claim
//! sources or close collection (the DO reads no configuration), `kind` in the `source_start`
//! answer (F5 needs the request kind to decide OpenAI retries), and `abandoned`/`hard_at`/`kind`
//! in the timer answer (F9 logs and schedules with them).

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::io::{HttpMethod, StoreApi, StoreError, StoreHttpRequest};
use crate::queue_msg::{SourceKind, TimerStage};

/// Default `SOURCE_LANES` when a caller omits it.
pub fn default_lanes() -> u32 {
    2
}

/// Default `MAX_JOBS_PER_REQUEST` when a caller omits it.
pub fn default_jobs_max() -> u32 {
    100
}

/// The kind of a request row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    Post,
    Preview,
    Probe,
}

impl RequestKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RequestKind::Post => "post",
            RequestKind::Preview => "preview",
            RequestKind::Probe => "probe",
        }
    }

    pub fn parse(s: &str) -> Option<RequestKind> {
        match s {
            "post" => Some(RequestKind::Post),
            "preview" => Some(RequestKind::Preview),
            "probe" => Some(RequestKind::Probe),
            _ => None,
        }
    }
}

/// A source to insert at admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSpec {
    pub idx: u32,
    pub url: String,
    pub kind: SourceKind,
    pub host_key: String,
}

/// A source claimed for processing: the caller sends its message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claimed {
    pub idx: u32,
    pub url: String,
    pub kind: SourceKind,
}

/// `POST /v1/admit` and `POST /v1/probe_admit`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdmitRequest {
    pub id: String,
    pub kind: RequestKind,
    #[serde(default)]
    pub guild_id: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub token: String,
    pub created_ms: i64,
    #[serde(default)]
    pub trusted: bool,
    #[serde(default)]
    pub hour_limit: i64,
    #[serde(default)]
    pub day_limit: i64,
    #[serde(default = "default_lanes")]
    pub lanes: u32,
    pub sources_max: i64,
    pub rows_max: i64,
    #[serde(default)]
    pub pre_issues: Vec<String>,
    #[serde(default)]
    pub sources: Vec<SourceSpec>,
}

/// The `/v1/admit` answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AdmitResponse {
    Admitted {
        stamp_id: Option<i64>,
        claimed: Vec<Claimed>,
        /// When the stamp was taken (with its id and user, it names the stamp exactly).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stamp_ms: Option<i64>,
    },
    AdmittedEmpty {
        stamp_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stamp_ms: Option<i64>,
    },
    Blocked {
        retry_after_s: f64,
        window: String,
        limit: i64,
    },
    OverBudget {
        meter: String,
        reset_unix: i64,
    },
    Duplicate,
}

/// `POST /v1/abort_admission`.
///
/// The stamp of a request with sources is the one recorded with the request, released with
/// it, so a retried undo can never touch another stamp. `stamp_id` is only needed for an
/// admission without a request (`admitted_empty`), and is used only together with its owner:
/// SQLite reuses the id of a deleted stamp, which may by then belong to someone else.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbortAdmission {
    pub id: String,
    /// The rate stamp `/admit` answered for an admission without a request.
    #[serde(default)]
    pub stamp_id: Option<i64>,
    /// The stamp's user: without it, `stamp_id` deletes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// When the stamp was taken (`/admit` answers it), to name the stamp exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp_ms: Option<i64>,
}

/// The `/v1/abort_admission` answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbortResponse {
    #[serde(default)]
    pub ok: bool,
    /// The request had already started dispatching (or closed), so it was not undone: it runs
    /// to its summary.
    #[serde(default)]
    pub kept: bool,
}

/// A source phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Fetch,
    Parse,
}

/// `POST /v1/source_start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStart {
    pub rid: String,
    pub idx: u32,
    pub phase: Phase,
    pub max_phase_ms: i64,
    #[serde(default = "default_lanes")]
    pub lanes: u32,
    #[serde(default = "default_jobs_max")]
    pub jobs_max: u32,
}

/// The `/v1/source_start` answer (`go` true or false).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStartResponse {
    pub go: bool,
    #[serde(default)]
    pub degrade: u8,
    #[serde(default)]
    pub page_stored: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub hard_at: i64,
    #[serde(default)]
    pub kind: Option<RequestKind>,
    /// `gone`, `ended` or `deadline` when `go` is false.
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub finalize: bool,
    #[serde(default)]
    pub claimed: Vec<Claimed>,
}

/// The `PUT /v1/page` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutPageResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /v1/source_done`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceDone {
    pub rid: String,
    pub idx: u32,
    #[serde(default)]
    pub issues: Vec<String>,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default)]
    pub job_count: u32,
    pub jobs: Box<RawValue>,
    #[serde(default = "default_lanes")]
    pub lanes: u32,
    #[serde(default = "default_jobs_max")]
    pub jobs_max: u32,
}

/// The `/v1/source_done` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SourceDoneResponse {
    Recorded {
        finalize: bool,
        claimed: Vec<Claimed>,
    },
    Duplicate {
        finalize: bool,
        claimed: Vec<Claimed>,
    },
    Late,
    Gone,
}

/// `POST /v1/timer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimerRequest {
    pub rid: String,
    pub stage: TimerStage,
    pub holder: String,
    #[serde(default = "default_jobs_max")]
    pub jobs_max: u32,
}

/// The `/v1/timer` answer (design 2.6 action table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TimerResponse {
    None,
    Finalize {
        #[serde(default)]
        abandoned: u32,
    },
    Interim {
        kind: RequestKind,
        app_id: String,
        token: String,
        created_ms: i64,
        sources_ended: u32,
        sources_total: u32,
        hard_at: i64,
    },
    ScheduleHard {
        hard_at: i64,
    },
}

/// `POST /v1/interim_done`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterimDone {
    pub rid: String,
    pub holder: String,
}

/// The `/v1/interim_done` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterimDoneResponse {
    #[serde(default)]
    pub finalize: bool,
}

/// `POST /v1/plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRequest {
    pub rid: String,
    pub lease_id: String,
    pub max_jobs: u32,
    /// This Worker ends a busy copy (or continuation) without sending a copy when the Store
    /// answers `covered` (the request's waiting copy is due): the Store keeps one chain of
    /// copies per request. An older Worker does not send it, and the Store mints a copy for
    /// each of its busy finalizes, as before.
    #[serde(default, skip_serializing_if = "is_false")]
    pub one_copy: bool,
}

/// The request part of a plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanInfo {
    pub kind: RequestKind,
    pub guild_id: String,
    pub app_id: String,
    pub token: String,
    pub created_ms: i64,
    pub pre_issues: Box<RawValue>,
    pub interim_sent: bool,
}

/// A source in a plan, in `idx` order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanSource {
    pub idx: u32,
    pub url: String,
    pub kind: SourceKind,
    pub status: String,
    pub issues: Box<RawValue>,
    pub retryable: bool,
    pub job_count: u32,
}

/// A source's job array covering seqs from `first_seq`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkPart {
    pub source_idx: u32,
    pub first_seq: u32,
    pub jobs: Box<RawValue>,
}

/// A verified team channel (design 2.2 `channels`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelRow {
    pub guild_id: String,
    pub team: String,
    pub channel_id: String,
    pub name: String,
    pub verified_ms: i64,
}

/// An `ok` plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub request: PlanInfo,
    pub sources: Vec<PlanSource>,
    pub jobs_found: u32,
    pub jobs_total: u32,
    pub cursor: u32,
    pub chunk: Vec<ChunkPart>,
    /// The JSON lines appended by `/step`, one outcome per line.
    pub outcomes: String,
    pub channels: Vec<ChannelRow>,
    #[serde(default)]
    pub poison_seq: Option<u32>,
    /// A delivery died while the cursor was at its job (this plan's predecessor included),
    /// whether it planned there or moved the cursor there first: it may have posted the job
    /// before its commit. An older Store does not send it (false).
    #[serde(default)]
    pub died_at_cursor: bool,
    /// The rate-limited handovers since the request's last post, counted by the Store for every
    /// finalize of the request (F6 step 4; a Store of version 2 counts them since the cursor
    /// last moved). An older Store does not send it (`None`): the count then travels in the
    /// messages, as it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalls: Option<u8>,
}

/// The `/v1/plan` answer. Serialized with the `status` tag at the top level; deserialized
/// through [`PlanWire`] because serde's tagged-enum buffering cannot carry `RawValue`s.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PlanResponse {
    Closed,
    NotReady,
    Busy {
        retry_in_s: u32,
        /// The lease minted for the copy the busy finalize sends of itself (an older Store
        /// mints none: the copy then carries no lease).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease: Option<String>,
        /// The request's waiting copy is due to look at it again: this busy copy (or
        /// continuation) ends without sending one (only to a Worker that sent `one_copy`).
        #[serde(default, skip_serializing_if = "is_false")]
        covered: bool,
    },
    Ok(Box<Plan>),
}

/// The flat wire form of [`PlanResponse`].
#[derive(Deserialize)]
struct PlanWire {
    status: String,
    #[serde(default)]
    retry_in_s: u32,
    #[serde(default)]
    lease: Option<String>,
    #[serde(default)]
    covered: bool,
    #[serde(default)]
    request: Option<PlanInfo>,
    #[serde(default)]
    sources: Vec<PlanSource>,
    #[serde(default)]
    jobs_found: u32,
    #[serde(default)]
    jobs_total: u32,
    #[serde(default)]
    cursor: u32,
    #[serde(default)]
    chunk: Vec<ChunkPart>,
    #[serde(default)]
    outcomes: String,
    #[serde(default)]
    channels: Vec<ChannelRow>,
    #[serde(default)]
    poison_seq: Option<u32>,
    #[serde(default)]
    died_at_cursor: bool,
    #[serde(default)]
    stalls: Option<u8>,
}

impl<'de> Deserialize<'de> for PlanResponse {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = PlanWire::deserialize(deserializer)?;
        match wire.status.as_str() {
            "closed" => Ok(PlanResponse::Closed),
            "not_ready" => Ok(PlanResponse::NotReady),
            "busy" => Ok(PlanResponse::Busy {
                retry_in_s: wire.retry_in_s,
                lease: wire.lease,
                covered: wire.covered,
            }),
            "ok" => {
                let request = wire
                    .request
                    .ok_or_else(|| serde::de::Error::missing_field("request"))?;
                Ok(PlanResponse::Ok(Box::new(Plan {
                    request,
                    sources: wire.sources,
                    jobs_found: wire.jobs_found,
                    jobs_total: wire.jobs_total,
                    cursor: wire.cursor,
                    chunk: wire.chunk,
                    outcomes: wire.outcomes,
                    channels: wire.channels,
                    poison_seq: wire.poison_seq,
                    died_at_cursor: wire.died_at_cursor,
                    stalls: wire.stalls,
                })))
            }
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["closed", "not_ready", "busy", "ok"],
            )),
        }
    }
}

/// An outcome line (`{"s":seq,"p":1|0,"l":line}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub s: u32,
    pub p: u8,
    pub l: String,
}

/// What happened to a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoneKind {
    /// Posted: commit the reservation (`key`), line STR-19.
    Posted,
    /// Not posted after a reservation: delete it (`key`), line = the issue.
    Abort,
    /// Not posted, nothing reserved: line = the issue.
    Issue,
}

/// The outcome of job `seq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepDone {
    pub seq: u32,
    pub kind: DoneKind,
    #[serde(default)]
    pub key: Option<String>,
    pub line: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The reservation of job `seq`: the new-format key first, then the legacy key (empty keys
/// removed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepReserve {
    pub seq: u32,
    pub keys: Vec<String>,
}

/// Give up the rest of the jobs (`stalls ≥ 5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GiveUp {
    pub line: String,
}

/// `POST /v1/step`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRequest {
    pub rid: String,
    pub lease_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<StepDone>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve: Option<StepReserve>,
    #[serde(default)]
    pub flush: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub give_up: Option<GiveUp>,
    /// Hand the lease over to a continuation: the Store replaces it with a fresh lease id (in
    /// the answer's `lease`) that only the continuation carries, so the sender's own redelivery
    /// can no longer dispatch beside it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub handover: bool,
    /// Give the lease back to this id, the holder that handed it over, while the continuation
    /// has not started. Sent by the first deployed version when a continuation's send failed;
    /// this code's senders take the lease back at their redelivery's `/plan` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_to: Option<String>,
    /// Answer with every outcome recorded so far, this step's included (the summary is built
    /// from them).
    #[serde(default, skip_serializing_if = "is_false")]
    pub outcomes: bool,
    /// This handover ends a chunk that posted nothing (a long 429, the call budget): the Store
    /// counts one more stall since the last post. An older Store ignores it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stall: bool,
    /// The wait of a `stall` handover's continuation (Discord's `retry_after`, in seconds; 0
    /// for the call budget): the rate-limit window in which no other stall is counted. Older
    /// Workers send none, and each of their stalls counts.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub wait_s: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// The reservation result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReserveResult {
    pub duplicate: bool,
    pub already: bool,
    /// The job's own reservation was already there: an earlier delivery reserved the job and
    /// died before its commit, maybe after posting it. A failed post then keeps the reservation
    /// (an `issue` outcome) instead of deleting it.
    #[serde(default)]
    pub own: bool,
}

/// The `/v1/step` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum StepResponse {
    Ok {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reserve: Option<ReserveResult>,
        /// The new lease id after a `handover` or `lease_to`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease: Option<String>,
        /// The request's outcome lines when `outcomes` was asked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcomes: Option<String>,
        /// After a `stall` handover: the rate-limited handovers counted since the request's
        /// last post (F6 step 4), which the next finalize reads at `/v1/plan`. An older Store
        /// does not send it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stalls: Option<u8>,
    },
    LeaseLost,
}

impl StepResponse {
    /// A plain `ok` (no reservation, lease, outcomes or stalls in the answer).
    pub fn ok() -> StepResponse {
        StepResponse::Ok {
            reserve: None,
            lease: None,
            outcomes: None,
            stalls: None,
        }
    }
}

/// `POST /v1/close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseRequest {
    pub rid: String,
    pub lease_id: String,
    #[serde(default)]
    pub delivered: bool,
}

/// `POST /v1/dlq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DlqRequest {
    pub rid: String,
    pub t: String,
    /// The lease a dead continuation carried.
    #[serde(default)]
    pub lease: Option<String>,
    /// The dead letter's own message id. A finalize sent without a lease held the lease under
    /// its message id, and a summary timer held the interim lease as `timer:{id}`; when Queues
    /// keeps the id across the dead-letter move (the local simulator does; the documentation
    /// does not say), the Store recognises that lease and releases it. A new id matches
    /// nothing.
    #[serde(default)]
    pub own_id: Option<String>,
    /// The stage of a dead timer.
    #[serde(default)]
    pub stage: Option<TimerStage>,
    #[serde(default = "default_jobs_max")]
    pub jobs_max: u32,
}

/// The `/v1/dlq` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DlqResponse {
    /// `none`, `finalize`, or `schedule_hard` (send the hard-stage timer for `hard_at`).
    pub action: String,
    /// The request was closed without a summary.
    #[serde(default)]
    pub gave_up: bool,
    #[serde(default)]
    pub hard_at: Option<i64>,
    /// Sources a dead timer's stage abandoned.
    #[serde(default)]
    pub abandoned: u32,
    /// The lease minted for the retry of a dead finalize (`finalize`); an older Store mints
    /// none, and the retry then carries no lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<String>,
}

/// `POST /v1/channel_put`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelPut {
    pub guild_id: String,
    pub team: String,
    pub channel_id: String,
    pub name: String,
}

/// `POST /v1/channel_delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelDelete {
    pub guild_id: String,
    pub team: String,
}

/// The `/v1/history_import` answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportResult {
    pub received: u32,
    pub unique: u32,
    pub upserted: u32,
}

/// The `/v1/history_count` answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCount {
    pub posted: u64,
    pub reserved: u64,
}

/// `POST /v1/history_delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryDelete {
    pub key: String,
}

/// The `/v1/history_delete` answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deleted {
    pub deleted: bool,
}

/// The `/v1/requests` answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestCounts {
    pub collecting: u64,
    pub ready: u64,
    pub dispatching: u64,
    pub closed_24h: u64,
}

/// `POST /v1/cpu_probe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuProbe {
    pub iterations: u64,
}

/// `{"ok": true}`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OkResponse {
    #[serde(default)]
    pub ok: bool,
}

/// The typed client of the Store DO.
pub struct StoreClient<'a, S> {
    api: &'a S,
}

fn decode<T: serde::de::DeserializeOwned>(
    route: &str,
    status: u16,
    body: &[u8],
) -> Result<T, StoreError> {
    if status != 200 {
        return Err(StoreError(format!(
            "store {route} answered {status}: {}",
            String::from_utf8_lossy(body)
        )));
    }
    serde_json::from_slice(body)
        .map_err(|e| StoreError(format!("store {route} answered invalid JSON: {e}")))
}

impl<'a, S: StoreApi> StoreClient<'a, S> {
    pub fn new(api: &'a S) -> Self {
        StoreClient { api }
    }

    async fn raw(
        &self,
        method: HttpMethod,
        route: &str,
        query: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Result<(u16, Vec<u8>), StoreError> {
        let response = self
            .api
            .call(StoreHttpRequest {
                method,
                route: route.to_string(),
                query,
                body,
            })
            .await?;
        Ok((response.status, response.body))
    }

    async fn post<B: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        route: &str,
        body: &B,
    ) -> Result<T, StoreError> {
        let bytes = serde_json::to_vec(body).map_err(|e| StoreError(e.to_string()))?;
        let (status, body) = self.raw(HttpMethod::Post, route, Vec::new(), bytes).await?;
        decode(route, status, &body)
    }

    pub async fn admit(&self, req: &AdmitRequest) -> Result<AdmitResponse, StoreError> {
        self.post("admit", req).await
    }

    pub async fn probe_admit(&self, req: &AdmitRequest) -> Result<AdmitResponse, StoreError> {
        self.post("probe_admit", req).await
    }

    pub async fn abort_admission(&self, req: &AbortAdmission) -> Result<AbortResponse, StoreError> {
        self.post("abort_admission", req).await
    }

    pub async fn source_start(&self, req: &SourceStart) -> Result<SourceStartResponse, StoreError> {
        self.post("source_start", req).await
    }

    fn page_query(rid: &str, idx: u32) -> Vec<(String, String)> {
        vec![
            ("rid".to_string(), rid.to_string()),
            ("idx".to_string(), idx.to_string()),
        ]
    }

    pub async fn put_page(
        &self,
        rid: &str,
        idx: u32,
        record: Vec<u8>,
    ) -> Result<PutPageResponse, StoreError> {
        let (status, body) = self
            .raw(HttpMethod::Put, "page", Self::page_query(rid, idx), record)
            .await?;
        decode("page", status, &body)
    }

    /// The stored page record, or `None` (404).
    pub async fn get_page(&self, rid: &str, idx: u32) -> Result<Option<Vec<u8>>, StoreError> {
        let (status, body) = self
            .raw(
                HttpMethod::Get,
                "page",
                Self::page_query(rid, idx),
                Vec::new(),
            )
            .await?;
        match status {
            200 => Ok(Some(body)),
            404 => Ok(None),
            other => Err(StoreError(format!("store page answered {other}"))),
        }
    }

    pub async fn source_done(&self, req: &SourceDone) -> Result<SourceDoneResponse, StoreError> {
        self.post("source_done", req).await
    }

    pub async fn timer(&self, req: &TimerRequest) -> Result<TimerResponse, StoreError> {
        self.post("timer", req).await
    }

    pub async fn interim_done(&self, req: &InterimDone) -> Result<InterimDoneResponse, StoreError> {
        self.post("interim_done", req).await
    }

    pub async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse, StoreError> {
        self.post("plan", req).await
    }

    pub async fn step(&self, req: &StepRequest) -> Result<StepResponse, StoreError> {
        self.post("step", req).await
    }

    pub async fn close(&self, req: &CloseRequest) -> Result<(), StoreError> {
        let _: OkResponse = self.post("close", req).await?;
        Ok(())
    }

    pub async fn dlq(&self, req: &DlqRequest) -> Result<DlqResponse, StoreError> {
        self.post("dlq", req).await
    }

    pub async fn channel_put(&self, req: &ChannelPut) -> Result<(), StoreError> {
        let _: OkResponse = self.post("channel_put", req).await?;
        Ok(())
    }

    pub async fn channel_delete(&self, req: &ChannelDelete) -> Result<(), StoreError> {
        let _: OkResponse = self.post("channel_delete", req).await?;
        Ok(())
    }

    pub async fn channels(&self, guild_id: &str) -> Result<Vec<ChannelRow>, StoreError> {
        let (status, body) = self
            .raw(
                HttpMethod::Get,
                "channels",
                vec![("guild_id".to_string(), guild_id.to_string())],
                Vec::new(),
            )
            .await?;
        decode("channels", status, &body)
    }

    pub async fn history_import(&self, text: String) -> Result<ImportResult, StoreError> {
        let (status, body) = self
            .raw(
                HttpMethod::Post,
                "history_import",
                Vec::new(),
                text.into_bytes(),
            )
            .await?;
        decode("history_import", status, &body)
    }

    pub async fn history_export(&self) -> Result<String, StoreError> {
        let (status, body) = self
            .raw(HttpMethod::Get, "history_export", Vec::new(), Vec::new())
            .await?;
        if status != 200 {
            return Err(StoreError(format!(
                "store history_export answered {status}"
            )));
        }
        String::from_utf8(body).map_err(|e| StoreError(e.to_string()))
    }

    pub async fn history_count(&self) -> Result<HistoryCount, StoreError> {
        let (status, body) = self
            .raw(HttpMethod::Get, "history_count", Vec::new(), Vec::new())
            .await?;
        decode("history_count", status, &body)
    }

    pub async fn history_delete(&self, key: &str) -> Result<Deleted, StoreError> {
        self.post(
            "history_delete",
            &HistoryDelete {
                key: key.to_string(),
            },
        )
        .await
    }

    pub async fn requests(&self) -> Result<RequestCounts, StoreError> {
        let (status, body) = self
            .raw(HttpMethod::Get, "requests", Vec::new(), Vec::new())
            .await?;
        decode("requests", status, &body)
    }

    /// `GET /v1/probe?rid=`: the probe's request, sources and page records (JSON), or `None`.
    pub async fn probe(&self, rid: &str) -> Result<Option<String>, StoreError> {
        let (status, body) = self
            .raw(
                HttpMethod::Get,
                "probe",
                vec![("rid".to_string(), rid.to_string())],
                Vec::new(),
            )
            .await?;
        match status {
            200 => String::from_utf8(body)
                .map(Some)
                .map_err(|e| StoreError(e.to_string())),
            404 => Ok(None),
            other => Err(StoreError(format!("store probe answered {other}"))),
        }
    }

    pub async fn cpu_probe(&self, iterations: u64) -> Result<(), StoreError> {
        let _: OkResponse = self.post("cpu_probe", &CpuProbe { iterations }).await?;
        Ok(())
    }
}

/// Parses an `outcomes` text into its lines (invalid lines are skipped).
pub fn parse_outcomes(text: &str) -> Vec<Outcome> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// A `Vec<String>` stored as raw JSON (`pre_issues`, `issues`).
pub fn raw_strings(raw: &RawValue) -> Vec<String> {
    serde_json::from_str(raw.get()).unwrap_or_default()
}
